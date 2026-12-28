# File history and storage: design

**Status:** designed on 2026-11-13 by the tech lead with the owner proxy, from the scope the
owner agreed on 2026-11-12 (the file-history initiative,
decisions 1–13 and the defaults accepted with them). Stacked on the speed-fast branch
(`feat/speed-fast`, PR #48).

**Changed by chunked storage (2026-11-17,** `docs/specs/2026-11-17-chunked-storage.md`**).** The
history rules below stand; how a version holds a file over the inline limit changed. Before
chunked storage that content was one S3 object named by `object_key`, and a version shared the
live file's key. Now it is a manifest of 4 MiB chunks (`chunk_ids` with `content_blocks`), and a
version copies the manifest, so versions, restores and copies share chunks by reference. The
per-key advisory locks (`lock_keys`, `release_keys`) are gone: every remover queues the chunk ids
leaving its row, with no lock, and the delete worker checks each id before it deletes the object.
The delete grace is a fixed hour, since presigned URLs are gone. Sections 1 to 3 and 5 to 8 are
rewritten for this; the server spec has the current tables and rules.

## Goal

Undo an agent's mistake, first; browse history like git, second. Only folders whose history
policy turns it on keep history; nothing else does, and nothing else gets slower.

At the same time, a chunk object in S3 is deleted only through a delete queue, written by the
transactions that remove the rows that held its id, and only after a check finds that no row
holds the id any more. No content is shared by hash, and no sweep deletes by inference.

## Done when

- In a folder with history on, every committed change of a file (save, create, delete, move,
  restore) is a version, with the one-minute merge of decision 4. A file or a folder can be
  read, listed, compared and restored as it was at any moment inside its history window.
- `blobs`, `snapshots`, both sweeps and the tenant settings `snapshot_retention_days` and
  `snapshot_keep_last` are gone. Uploads that never commit and chunks that no row holds any more
  are deleted through the delete queue.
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

## Context (feat/speed-fast, a39f3e2; before chunked storage)

- **Content.** A file's content is in `nodes`: `content_text` or `content_bytes` (inline, up to
  `inline_max_bytes`, 256 KiB by default) or `blob_sha256`, which names a `blobs` row (SHA-256,
  random S3 key). Files and snapshots share a blob by hash (`store/blob_rows.rs`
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
team lead, except 1 and 10, which the owner decided on 2026-11-13; the issue's decisions
comment lists each with its implications and reversibility.

1. **Every version holds its own content; chunks are shared by reference** (owner,
   2026-11-13; issue #49, question on how a version holds content; the sharing reversed by
   chunked storage on 2026-11-17, decision 5 of the file-history initiative note). The owner's
   words: "for the inline row (content columns) - copy the content, for the s3. have the same s3
   reference key." Every version except a delete version stores, when it is made, its own copy of
   inline bytes in `versions.content`, or its own copy of the live file's manifest in
   `versions.chunk_ids` and `versions.content_blocks` (never an S3 copy). Before chunked storage
   a version named the live file's one S3 key in `versions.object_key`; since then it names its
   chunks. One chunk id can be held by a node and any number of versions, and by more than one
   node after a restore to another path or a copy. A chunk id is queued for deletion when a row
   that held it goes, and its object is deleted only once the delete worker's check finds that no
   node and no version holds the id. Cost: a versioned inline save writes its bytes twice (node
   and version), and storage grows by one inline copy per version; S3 content is never copied.
2. **A version's key is the change that started it** (proxy, question on version keys). A merge never moves it. Op,
   actor, carrier and start time come from that `changes` row by a join. The path is copied
   onto the version (it never changes: a move makes a new version), so a point-in-time view
   scans only versions that still exist, not the whole change log under a folder (spec review).
3. **The window is copied onto each version** (`window_days`, with `policy_node_id`) when it is
   made (proxy, question on windows). A policy change on an anchor updates the versions it made.
4. **One expiry rule:** a version goes once `expires_at` (the time its state ended plus its
   window) has passed (proxy, question on expiry; `expires_at` stored so the pass reads an index, spec review).
5. **Every new version becomes the file's newest version**: `nodes.history_change_id` is set to
   it, whatever its kind (spec review).
6. **A save merges only into the newest version, when a save started it**, by the same actor in
   the same clock minute, and only while the file's folder is versioned now (proxy, question on the merge).
7. **Old content is addressed by path at a moment** (proxy, question on addressing old content): `?at=<change id | timestamp>`
   on `GET /v1/files`, `GET /v1/stat` and `GET /v1/list`. `at_change` goes. A version answers
   for a moment only while its state still held (proxy pre-review).
8. **Every file that becomes versioned gets a version at once** (proxy, question on baselines, and spec review): a
   policy change that turns history on for files (on, or `inherit`/removal of an `off` anchor
   under an `on` one) writes a baseline for them in the same transaction, capped by
   `limits.max_subtree_nodes`; moves in write a move version. A folder view or restore earlier
   than the history start is refused.
9. **A folder restore never replaces or deletes content that has no version** (proxy, question on folder restore). It
   has no `overwrite`.
10. **A file's history follows the file's current access** (owner, 2026-11-13; issue #49,
    question on who sees old content). Every version of a file is shown to whoever may read
    the file now, wherever the version was written. The carrier recorded when a version was
    written is not checked. On top of the owner's rule (team lead, 2026-11-13): a deleted
    file's versions show to whoever may read the carrier recorded on its delete change, while
    that carrier's node exists; once it is gone, only admins see them, so a restricted folder
    deleted with its files does not hand their past to the readers of its parent. The owner's reason: the usual model, as in Google Drive: whoever has access to a
    document now sees its history. So a version written under a hidden folder becomes visible
    when the file moves to a readable folder, and a file moved under a restricted folder hides
    all its versions, those written at an open path too. `GET /v1/changes` is the audit log,
    not old content, and keeps its row rule (recorded and current carrier).
11. **Deletes wait a grace period** (proxy, question on the delete grace): a fixed 1 h (`OBJECT_DELETE_GRACE`). Before chunked storage it was the larger of 1 h and `limits.presign_ttl_secs`; presigned URLs are gone, so only the hour remains.
12. **Purge removes the past, never the present version** (proxy, question on purge).
13. **History size per versioned folder is on `GET /v1/anchors?path=`** (proxy, question on history size). The two
    gauges are labelled by tenant only (team lead: per-folder labels give unbounded series).
14. **CLI** `history`, `show`, `diff`, `restore`, `anchor set --history`, `anchor ls`,
    `anchor purge` (proxy, question on the CLI). `log`, `versions` and `cat --at` go.
15. **A seeded random test checks the invariant after every step** (team lead, proxy question on testing); the
    checker is written with the first version code, the random driver once restore and purge
    exist.
16. **Words.** "Version" today means the version number in the ETag, and "read rule" means a
    live file's columns. From this work, a **version** is a stored state of a file in its
    history, and the counter is the **version number**. "Snapshot" goes. New glossary terms are
    written with the code that introduces them (owner, 2026-11-12): version, version number,
    history policy, history window, history start, point-in-time view, baseline, folder
    version, delete queue, pending upload.

17. **Folders have their own history rows** (team lead, after an owner question, "how is
    `ls docs --at 14:00` efficient?"). As first designed, `list?at=` scanned every version under
    the folder (the whole subtree, the whole window) and built implicit folders from deeper
    rows, so its cost grew with the subtree's history. Folders stay implicit (no folder nodes);
    where a folder's parent is versioned now, a new table `folder_versions` records when the
    folder started (the first entry under it) and ended (the last entry left), and versions store `parent_path`. A
    point-in-time view reads only the folder's direct children. Cost: one statement per
    versioned write that adds or removes a file at a path, under per-folder locks (section 5,
    "Folder versions"); unversioned writes are unchanged.

## Design

### 1. The content invariant

> **Invariant.** Every version inside its window (except a delete version) and every live file
> has its content: inline bytes, or a manifest whose chunk objects all exist in the bucket. A
> chunk object is deleted only after a check finds that no node and no version holds its id.

Every version except a delete version holds its own content: a copy of the inline bytes, or a
copy of the manifest (decision 1). A version never reads from another version or from the live
file, so removing versions in any order never breaks the rest. A chunk object under the tenant
prefix is, at any moment, held by at least one `nodes` or `versions` manifest, or is a
`object_uploads` row (a pending upload), or an `object_deletes` row (a queued delete), or already
deleted. A queued id may still be held by a row: the worker drops its row instead of deleting the
object.

A second rule follows from decision 8: **every live file in a folder versioned now has a version
that is not ended**, and `nodes.history_change_id` names it. A third covers folders (decision
17): **every live folder whose parent is versioned now has an open `folder_versions` row, and no
ended folder row of such a folder has a live entry under it** (unless a newer open row for that
path exists). Rows left from a period when the parent was not versioned are reconciled at
turn-on (section 5, "Folder versions").

All three are checked by one test function (see "Testing") after every step of every history test.

### 2. Schema (one new migration, `0008_file_history.sql`)

Clean break, no data migration (note 4 default; no live installs). The migration as designed;
chunked storage (migration `0011_chunked_storage.sql`) has since replaced `object_key` by `chunk_ids
UUID[]` (with `content_blocks`, from `0009_content_hash.sql`), keyed `object_uploads` and
`object_deletes` by `chunk_id UUID`, and the btree indexes on the key by GIN indexes on
`chunk_ids`. The columns below are shown as they are now. The migration:

- drops `snapshots` and `blobs` (with `nodes_blob`, `snapshots_blob`, `blobs_object_key`: indexes of the storage before chunked storage) and
  `nodes.blob_sha256` with its foreign key;
- adds to `nodes`:
  - `chunk_ids UUID[]`: the file's manifest, for content over the inline limit, with
    `content_blocks`. The storage checks of migration 0005 are recreated with `chunk_ids` in
    place of `blob_sha256` (`nodes_file_has_content`, `nodes_file_text_is_alone`,
    `nodes_text_content_matches_size`, `nodes_link_has_no_content`,
    `nodes_dir_has_no_content`). A GIN index `nodes_chunk_ids` on `chunk_ids`: a chunk id can be
    held by several rows (section 3, "Shared chunks").
  - `history_change_id BIGINT`: the file's newest version, or NULL. Not a foreign key.
  - replaces `snapshots BOOLEAN` with `history BOOLEAN` (anchor only; NULL inherit, true on,
    false off), `history_window_days INTEGER`, `history_since TIMESTAMPTZ` and `history_until TIMESTAMPTZ` (see
    4). The shape
    checks name `history` where they named `snapshots`, and add
    `CHECK (history IS NOT TRUE OR (history_window_days BETWEEN 1 AND 365 AND history_since IS NOT NULL))`.
- adds `purge` to the `changes.op` check, and the index `changes_created` on
  `changes (tenant_id, created_at, id)`, so `at=<time>` finds its change in one probe
  (section 8);
- creates four tenant tables, hash-partitioned by `tenant_id` (32 partitions), with row-level
  security and grants like `idempotency_keys`:

```sql
CREATE TABLE versions (
    tenant_id       UUID NOT NULL,
    change_id       BIGINT NOT NULL,        -- the change that started it; stable
    node_id         UUID NOT NULL,          -- not a foreign key: versions outlive nodes
    path            TEXT COLLATE "C" NOT NULL,   -- the start change's path; never changes
    parent_path     TEXT COLLATE "C" NOT NULL,   -- the folder that path is in; copied like path
    kind            TEXT NOT NULL CHECK (kind IN ('save', 'create', 'restore', 'move',
                                                  'delete', 'baseline')),
    content         BYTEA COMPRESSION lz4,  -- its own copy of the inline bytes, text or binary
    chunk_ids       UUID[],                 -- its manifest, shared with the node and other versions
    content_blocks  BYTEA,                  -- the block hashes of those chunks
    content_sha256  BYTEA,                  -- after merges; NULL on a delete version
    size_bytes      BIGINT,                 -- after merges; NULL on a delete version
    window_days     INTEGER NOT NULL CHECK (window_days BETWEEN 1 AND 365),
    policy_node_id  UUID NOT NULL,          -- the anchor whose policy made it
    updated_at      TIMESTAMPTZ NOT NULL,   -- its last merged save (a baseline: its start)
    superseded_by   BIGINT,                 -- the change that ended its state (its time: a join)
    expires_at      TIMESTAMPTZ,            -- that change's time + window_days
    PRIMARY KEY (tenant_id, change_id),
    CHECK (content IS NULL OR chunk_ids IS NULL),
    CHECK (kind <> 'delete' OR (content IS NULL AND chunk_ids IS NULL AND content_sha256 IS NULL)),
    CHECK (kind = 'delete' OR content IS NOT NULL OR chunk_ids IS NOT NULL),
    CHECK ((superseded_by IS NULL) = (expires_at IS NULL))
) PARTITION BY HASH (tenant_id);
CREATE INDEX versions_node ON versions (tenant_id, node_id, change_id DESC);
CREATE INDEX versions_path ON versions (tenant_id, path, change_id DESC);
CREATE INDEX versions_parent ON versions (tenant_id, parent_path, path, change_id DESC);
CREATE INDEX versions_policy ON versions (tenant_id, policy_node_id);
CREATE INDEX versions_expiry ON versions (tenant_id, expires_at) WHERE expires_at IS NOT NULL;
CREATE INDEX versions_chunk_ids ON versions USING gin (chunk_ids) WITH (fastupdate = off);

CREATE TABLE folder_versions (          -- when a folder existed, while its parent is versioned
    tenant_id       UUID NOT NULL,
    path            TEXT COLLATE "C" NOT NULL,
    parent_path     TEXT COLLATE "C" NOT NULL,
    change_id       BIGINT NOT NULL,        -- the change that started it (first file under it)
    superseded_by   BIGINT,                 -- the change that ended it (last file left)
    expires_at      TIMESTAMPTZ,            -- that change's time + window_days
    ended_carrier   UUID,                   -- the folder's own carrier when it ended
    window_days     INTEGER NOT NULL CHECK (window_days BETWEEN 1 AND 365),
    policy_node_id  UUID NOT NULL,
    PRIMARY KEY (tenant_id, change_id, path),
    CHECK ((superseded_by IS NULL) = (expires_at IS NULL)),
    CHECK ((superseded_by IS NULL) = (ended_carrier IS NULL))
) PARTITION BY HASH (tenant_id);
CREATE INDEX folder_versions_parent ON folder_versions (tenant_id, parent_path, path, change_id DESC);
CREATE INDEX folder_versions_open ON folder_versions (tenant_id, path) WHERE superseded_by IS NULL;
CREATE INDEX folder_versions_policy ON folder_versions (tenant_id, policy_node_id);
CREATE INDEX folder_versions_expiry ON folder_versions (tenant_id, expires_at)
    WHERE expires_at IS NOT NULL;

CREATE TABLE object_uploads (           -- pending uploads
    tenant_id     UUID NOT NULL,
    chunk_id      UUID NOT NULL,
    started_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    heartbeat_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, chunk_id)
) PARTITION BY HASH (tenant_id);
CREATE INDEX object_uploads_stale ON object_uploads (tenant_id, heartbeat_at);

CREATE TABLE object_deletes (           -- the delete queue
    tenant_id        UUID NOT NULL,
    chunk_id         UUID NOT NULL,
    queued_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    attempts         INTEGER NOT NULL DEFAULT 0,
    next_attempt_at  TIMESTAMPTZ NOT NULL,   -- queued_at + grace, then moved by backoff
    PRIMARY KEY (tenant_id, chunk_id)
) PARTITION BY HASH (tenant_id);
CREATE INDEX object_deletes_due ON object_deletes (tenant_id, next_attempt_at);
```

A version's op, actor, carrier and start time are those of its `changes` row (`change_id`);
`changes` is never pruned, so the join always finds it. `path` is copied from that row.

A chunk's object is `{prefix}/tenants/{tenant}/chunks/{chunk id}` (`ChunkKey`; before chunked
storage, `{prefix}/tenants/{tenant}/blobs/{uuid}` named by `object_key`); `tenant_blob_prefix` and
`list_older_than` went with the orphan sweep. `BlobStore` has `delete_many` (S3 DeleteObjects,
up to 1,000 keys). Nothing copies an S3 object: a version or a restored file copies the manifest.

### 3. Content storage without history

This part works in every folder, with history on or off.

- **Pending upload.** Before the first byte of a new chunk goes to S3, its id is registered in
  `object_uploads`, one statement for each batch of chunks, in its own short transaction on a
  connection taken before any locked transaction of the request. From then until the request's
  write transaction ends, one task refreshes `heartbeat_at` of all its rows every minute
  (`UPLOAD_HEARTBEAT`), including the wait for locks and the commit. The write transaction that
  stores the chunks runs `DELETE FROM object_uploads ... RETURNING`: too few rows returned means
  the worker already queued an id, and the write fails with `unavailable` (retry), so a live file
  never names a queued upload; its request then queues the ids again, because a slow `PUT` may
  have created the object after the worker deleted it. A refused or failed write moves its ids
  from `object_uploads` to `object_deletes` in one small transaction. The worker moves rows whose
  `heartbeat_at` is older than 15 minutes (`UPLOAD_STALE_AFTER`) to the queue. This replaces the
  orphan sweep; nothing lists the bucket (only the `chunks check` command does).
- **Edit** uploads a large result with no transaction open: the locked transaction computes the
  result; if it is over the inline limit, it rolls back, the result is registered and uploaded,
  and it is committed with the version read first as an `If-Match` precondition (a lost race
  answers `version_conflict`, as a concurrent edit does). So no edit holds a connection while it
  uploads, and every attempt's upload is registered.
- **Overwrite and delete.** Inline content is overwritten or deleted with the row. Whatever takes
  chunk ids out of a row (an overwrite, a delete, a merge replacing a version's manifest, expiry,
  purge) queues the ids leaving that row (`object_queue::queue_dropped`), in one statement at the
  end of its transaction, whether or not another row still holds them (before chunked storage,
  `release_keys` queued a key only if no other row referenced it). A save queues only the ids its
  new manifest lacks, so a delta write that keeps most chunks queues few. The write path reads
  `chunk_ids` and `history_change_id` in the `FOR UPDATE` statement it already runs
  (`node::locked_file`), so an unversioned save of an inline file runs no extra statement.
- **Shared chunks.** One chunk id can be held by one node and any number of versions, and by more
  than one node after a restore to another path or a copy. There is no lock per chunk (before
  chunked storage, every adder and remover of a key took an advisory lock on it). A chunk id
  enters a manifest only by copying it from a row the transaction holds locked (a new version
  copies the node it holds `FOR UPDATE`; a restore locks its source version `FOR SHARE`; a copy
  locks its source node `FOR SHARE`) or by adopting the transaction's own pending upload. Chunk
  ids are never reused, so once no committed row holds an id, no row ever will again: the check
  is monotone, and the delete worker may delete the object whenever it gets to it. Expiry's
  `SKIP LOCKED` skips a version a restore holds; purge waits for it. **Lock order** everywhere:
  path locks (as today), node rows, version rows, folder locks (section 5, "Folder versions").
  The advisory locks use the two-integer form `pg_advisory_xact_lock(class, hash)`, one class for
  folders, a key space that does not overlap the single-bigint path locks.
- **Identical uploads** are not deduplicated: each upload is its own chunks, held by the node
  that stores it and later by its versions. `claim_blob`, `blob_object_key`,
  `touch_snapshot_blob` and `delete_orphaned_upload` are gone.
- **Delete worker.** The job `object_deletes` in `job_runs` (interval
  `jobs.object_delete_interval_secs`, default 60). Per tenant, in batches of 1,000, in three
  short transactions with none open across an S3 call: claim due rows (`next_attempt_at <=
  now()`, `FOR UPDATE SKIP LOCKED`) by moving their `next_attempt_at` 5 minutes ahead
  (`DELETE_CLAIM_LEASE`); check them with `mindmount_unused_chunks`, keeping the ids no node and
  no version holds and whose row was not re-queued since the claim; delete those objects with
  `delete_many`, then remove the rows done, and the rows of ids still held, in one transaction.
  "Not found" counts as done, so a crash between the S3 delete and the row delete is harmless and
  the job is safe to run twice. A failed delete increments `attempts` and moves
  `next_attempt_at` by exponential backoff (doubling from 1 min, capped at 1 h); the error is
  logged with the tenant and the attempt count and counted in
  `mindmount_object_delete_failures_total`. A check with no tenant set is an error: nothing is
  deleted and the rows stay claimed until the lease ends. The same job moves stale pending
  uploads to the queue.
- **Grace.** A queued row's first `next_attempt_at` is `now()` plus a fixed 1 h
  (`OBJECT_DELETE_GRACE`), so a read that started before the drop works until it ends (before
  chunked storage the grace was the larger of 1 h and `limits.presign_ttl_secs`, for presigned
  URLs). An id queued again is due at the later time, so the last drop gets the full grace. An
  upload that never committed waits the same hour.
- **Config.** `jobs.unreferenced_grace`, `jobs.orphan_grace` and
  `jobs.orphan_sweep_interval_secs` are gone; `jobs.object_delete_interval_secs` is new (it
  follows the existing per-job interval pattern); the heartbeat, the stale time, the lease and
  the grace are named constants. Tenant settings `snapshot_retention_days` and
  `snapshot_keep_last` are gone, with their operator defaults.
- The bucket needs no lifecycle rule: every object is written with one plain `PUT`, so there is
  no multipart upload to abort (`migrate --s3-lifecycle` is gone).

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
  off records the start the path had, the anchor's own or the one it inherited (team lead,
  2026-11-13: an off anchor under an on one would otherwise have no start, and a view of it
  before the parent's start would answer in part), and keeps it until the next start.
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
    kind `baseline` (never a merge target, like a create or a restore), with a copy of the
    node's inline bytes or its manifest, with the anchor's window. `nodes.history_change_id` is set
    to it. An ended version the pointer named before keeps its own content.
  One statement each for the resumes, the inserts and the pointer update; one more for the
  folder rows (section 5, "Folder versions"). Over
  `limits.max_subtree_nodes` entries below the anchor (files, folders and links, versioned
  or not) the request is `too_large`, and the message says to turn history on per subfolder.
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
  (history was never on there) has no folder view at all; file reads and `history`
  still work. Turning off
  (or removing the anchor) changes no version: versions age out under their own
  window and stay readable meanwhile.
- Each change writes one `policy` audit row as today; its context records `history` and
  `window_days`.
- An anchor set to inherit keeps its `history_until` (and `history_since`) columns, so the
  folder-view refusal still finds them. So does a removed one (team lead, 2026-11-13):
  `DELETE /v1/anchors` of an anchor with either stamp set clears its ACL and policy and keeps
  the row as an inherit anchor with its stamps (the policy change is then that of `null`), and
  removing the ACL of such an anchor keeps it too. Only an anchor with no stamps is deleted.
  A repeated `DELETE` of such an anchor answers 204, writes its `policy` audit row and
  changes nothing else.
- `GET /v1/anchors?path=` (`fs:admin`, new): each anchor at or below `path` with its policy,
  window, `history_since`, and, for an anchor that made versions, its version count and
  content bytes in Postgres and in S3 (computed by query when asked; a chunk that several
  versions share counts once per version). Paged with `cursor`
  and `limit` like `list`.

### 5. Versions on the write path

Every committed change of a file whose folder is versioned now (the resolver's `history` is set
for its path) makes a version, except as listed. All of it runs in the write's transaction,
under the path locks and the node row lock the write path already holds. A file in a folder not
versioned now never gets a new version.

**How a version holds content.** A version copies the live file's content when it is made, in
SQL from the node row it holds (`INSERT ... SELECT` from `nodes`, after the node write): inline
bytes into `versions.content`, or the node's manifest into `versions.chunk_ids` and
`versions.content_blocks` (the same chunk ids; no S3 copy). A delete version has none. The copy
reads the ids from the node row the write holds `FOR UPDATE`, so it needs no other lock
(section 3, "Shared chunks").

**Ending the newest version** (`versions::end_newest`; `end_newest_many` for several files). A content change, a delete, or a move
(with neither side versioned) of a file whose `history_change_id` names a version that is not
ended, while the file is not versioned now, ends that version: `superseded_by` is the change, `expires_at` is now plus its window, and
the pointer is cleared. One statement, run only when the pointer is set. This keeps the read
rule of section 8 (a version answers only while its state still held).

**Every new version** (any kind) sets `superseded_by` (its own change) and
`expires_at` on the node's previous newest version if not set, and sets
`nodes.history_change_id` to itself (for a delete, the node row is gone). It takes `window_days`
and `policy_node_id` from the policy at its own path; a move-out version takes the source's
policy.

| Change | In a folder versioned now | Not versioned now, `history_change_id` set |
|---|---|---|
| save (`write`, `edit`, append) | merge (below), or a new version with a copy of the new content | end the newest version; no version |
| `create` | a new version with a copy of the content | – |
| `restore` | a new version with a copy of the content (never a merge target) | – |
| `delete` | a delete version (kind `delete`; ended by its own change) | end the newest version |
| move within versioned folders | a move version with a copy of the content | – |
| move in (from a folder not versioned) | a move version with a copy of the content | – |
| move out (to a folder not versioned) | a move version with a copy of the content, ended by its own change; it stays the newest (the pointer names it, for a resume) until the next content change or move with neither side versioned clears the pointer | – |
| move with neither side versioned | – | end the newest version and clear the pointer (history turned off since left it current); an ended one keeps its path then |
| `metadata`, `acl`, `link` | no version | no version |

A save whose hash equals the live file's makes no version and merges nothing. The live file
gets the new content (an upload is new chunks) and the ids its new manifest lacks are queued;
the newest version still holds them, so the worker's check keeps their objects.

"Move in" and "move out" are decided per file by the policy at the source and at the
destination; for a folder move the destination policy is evaluated with the anchors that move
inside the subtree. A folder move records one version per moved file (scope decision 8), in one
statement, inside the existing `limits.max_subtree_nodes` cap.

**The merge.** A save merges when the node's `history_change_id` names a version that is not
ended, of kind `save` (a `write` or `edit` made under history; never a create, restore, move
or baseline), by the same actor, with
`date_trunc('minute', updated_at) = date_trunc('minute', now())` (database clock, transaction
start), and the folder is versioned now. A merge replaces the version's content copy (the new
inline bytes, or the node's new manifest) and sets its `content_sha256`, `size_bytes` and
`updated_at`, after the node write; the ids of the version's old manifest that the new one lacks
are queued. No versions row
is added. The `changes` row is written as today, so the audit log keeps every save (who, when,
size, hash); merged-away saves have no content to restore.

**Statements and their order.** A write runs today's statements in today's order (node write,
then its `changes` row); the history statements come after both, so a version copies the new
content and knows its change id; then one statement queues the chunk ids that left a row (the
node's old manifest, a merged version's old manifest). A versioned single write thus adds one
merge `UPDATE versions` or one `INSERT versions` (with the previous version's supersede in the
same statement through a CTE) and one `UPDATE nodes SET history_change_id`; with S3 content, the
queue statement. A write not versioned now runs `end_newest` only when the pointer is set.
Unversioned inline writes keep today's statements exactly; an unversioned S3 overwrite or delete
runs the one queue statement. **Batch:** each `/v1/batch` item follows the same rules
as a single save or delete; after today's node writes and change rows the bulk path adds, only
when an item needs them, one `UPDATE versions` for the merges, one `INSERT versions`, one
`end_newest_many` for the items not versioned now, one `UPDATE nodes` for the pointers, and one
one queue statement for the chunk ids its deletes and replaces dropped. A batch adds no chunk
reference (it writes inline content only). A batch in an unversioned folder whose files have no
`history_change_id`, no S3 content and no folder whose parent is versioned now runs none of
them.

#### Folder versions

Folders stay implicit (no folder nodes). `folder_versions` records when each folder existed
while its parent was versioned, so a point-in-time view reads only direct children
(decision 17).

- **Driven by the parent.** A folder F has folder rows while the effective policy of parent(F)
  is on, whatever F's own policy: the rows exist so that F appears in its parent's
  point-in-time view. Each row takes `window_days` and `policy_node_id` from the policy of
  parent(F). No content, no keys.
- **Start and end.** As in the live model, a folder exists while any entry (a file, a link or an
  anchor) is under it. It **starts** (a row inserted, `change_id` = the change) when the first
  entry lands under it, and **ends** (`superseded_by` = the change, `expires_at` = its time
  plus the window) when the last entry leaves. An ending row records the folder's own
  carrier then (`ended_carrier`, team lead, 2026-11-13): that of the deepest node on the
  folder's chain as it was before the request, counting the anchors the request deleted or
  moved away (passed in by the folder delete and the move, with their carrier before; one
  of them wins over a node now at the same path). It is computed in the same statement,
  only for the rows that end, reads no `changes`, and decides who sees the folder in the past
  once it is gone (section 7). A row left open from an earlier period that a turn-on ends
  gets a carrier no node has, since who could read the folder when it emptied is not known.
- **Which writes.** Only changes that add an entry at a path or remove one (create, delete,
  move, a restore that returns a file) touch folder rows; a save of an existing file does not.
  The affected folders are the ancestors of the path (both paths for a move, and the moved
  folders at their old and new paths) whose parent is versioned now, computed in Rust from the
  resolver's anchors. A write whose path has no such folder runs nothing, so unversioned
  writes keep the pinned statement counts.
- **One statement per request.** A CTE over the affected folders starts each one with no open
  row and ends each open one with no live entry left under it. The existence probe is an index
  probe with `LIMIT 1` over the folder's range in live `nodes` (`path >= 'folder/' AND path <
  'folder0'`, the existing range idiom, no filter on the kind), run after the node writes;
  never a count. A folder move or delete covers every affected folder in its one statement,
  inside the existing `limits.max_subtree_nodes` cap.
- **Per-folder locks.** "Last entry leaves" races: two sessions that delete the last two files
  at once each still see the other's file, and the folder never ends; a create racing the last
  delete likewise. So a writer takes a transaction-scoped advisory lock per affected folder,
  sorted, in one statement, in the folder lock class (section 3), after its row locks, ahead of
  the first history statement. These locks do not interact with
  the shared and exclusive path locks; they are held to commit, and only for folders whose
  parent is versioned now.
- **Turn-on, window, expiry, purge.** A policy change that turns history on takes the set of
  folders that newly get rows (folders whose parent's effective policy goes from not on to on),
  each with its own policy as the file baseline does: it starts a row for each one that has a
  live entry and no open row, and ends each open row of a folder there that has no live entry
  (rows left open from an earlier on-period), inside the same `limits.max_subtree_nodes` cap,
  under the folder locks. A window change updates the anchor's
  folder rows as it does its versions. Expiry and purge remove ended folder rows like versions
  (no content, no keys). Turning off changes no row, as for versions.

### 6. Expiry

The `maintenance` job, per tenant, in batches of 1,000, removes versions with
`expires_at < now()` (database clock), oldest first. **Lock order**, the same as writers: it
first locks the node rows of the batch (`SELECT ... FROM nodes ... FOR UPDATE SKIP LOCKED`; a
skipped node's versions wait for the next pass), then the versions rows. For each removed
batch (`versions::release`):

- the version rows are deleted; inline bytes go with the rows;
- a `nodes.history_change_id` that names a removed version (a moved-out file whose window
  passed) is set to NULL;
- the chunk ids that left the rows are queued, in one statement with no cap and no lock: the
  delete worker's check keeps the object of an id the live file or another version still holds.

Every version holds its own content, so the order in which versions go never matters.

The pass also prunes idempotency keys, as today, and sets the gauges
`mindmount_history_versions{tenant}` and `mindmount_history_bytes{tenant}`.

This keeps every version from the window plus each file's version as of the window start
(scope decision 3): the version current at the window start ends inside the window.

The same pass removes `folder_versions` rows with `expires_at < now()` (no locks beyond the
rows; they hold no content).

### 7. Access

- New scopes: `fs:history` (the log and version lists: who, when, what, path, size, hash, no
  content) and `fs:versions` (old content: `?at=` reads, diffs, point-in-time listings), which
  implies `fs:history`. `fs:admin` implies both. `fs:read` alone shows no history. `Scopes`
  gains two flags. Open mode's default identity scope stays `fs:read fs:write` (history needs
  the scope header or no headers, which is root); the `token` command, the playground and the
  README examples name the new scopes where they show history.
- `GET /v1/changes` moves to `fs:history` and keeps its row visibility rule (recorded carrier
  and current carrier), its redaction of moves, and admin-only `acl`, `policy` and now `purge`
  rows. It is the audit log, not old content, so decision 10 does not change it.
- `GET /v1/versions` needs `fs:history`. On `GET /v1/files`, `GET /v1/stat` and `GET /v1/list`,
  a request with `at` needs `fs:versions`; without `at` it is unchanged.
- Restore needs `fs:versions` and `fs:write`; the policy, `GET /v1/anchors` and purge need
  `fs:admin`.
- **Path ACLs on top** (owner, 2026-11-13; decision 10). A file's history is shown when the
  caller can read the file's **current access**: for a live file, the carrier of its current
  path (its own node's carrier); for a deleted file (team lead, 2026-11-13, on top of the
  owner's rule), the carrier recorded on its delete change while that carrier's node exists,
  and admins only once it is gone. `store::history::file_visibility` is the one place that
  decides it. The carrier recorded on a delete change is that of the path the file was at when
  it was deleted, so it can differ from the folder the file's versions were written in when the
  file moved through folders that are not versioned (decision 10 judges by the delete change,
  not by the versions' paths). A past folder can list with all its files hidden: the folder
  follows its own carrier, each file its own access. Every version of a visible file shows, wherever it was written; every
  version of a hidden file is left out. The carrier recorded on a version's start change is
  not checked. A read by path at a moment (`?at=`) checks the file that answers there (its
  current access as above), not the old path. A folder in a point-in-time view (an entry of
  `list?at=`, `stat?at=` of a folder, or the folder `list?at=` lists) follows the same rule
  (team lead, 2026-11-13, fail closed): while it is live now (it has live entries), the
  caller must read the current carrier of its path; once it is gone, its own carrier when its
  newest folder row ended (`ended_carrier`, section 5), while that carrier's node exists, and
  admins only after that. Each folder keeps its own carrier, whatever request ended it: a
  restricted folder deleted with its files, or with the open folder above it, hides its name
  as well as its files, and a folder emptied by a delete elsewhere (a link that went with its
  target) is shown by its own carrier, not the deleted folder's. A folder whose row a turn-on
  ended (it emptied while history was off) is for admins only. The folder filter is in the page query,
  with the same batches and scan cap as files.
  `list?at=` keeps its pages full without collecting every candidate: the page query joins
  `nodes` and filters live files by their carrier in SQL; the deleted files of each scanned
  batch go through `file_visibility` in Rust; the server scans further batches until the page
  is full or a scan cap (a multiple of the page size) is reached, and then answers with
  `next_cursor` set, so a short page means "more may follow", never "done". The version list
  checks one file, so it filters nothing per row. A file restore also checks this
  access on the source. Not found and forbidden both answer `not_found`. Token `paths` apply
  to every path a history answer shows, for admins too: a version at a path outside them is
  left out, and a requested path outside them keeps its `403 forbidden`.
- A "history starts at <time> under <folder>" message names the folder only when the caller can
  read it, and is given only after the access check.

### 8. Reading the past

`at` is a change id or an RFC 3339 timestamp. A timestamp means "the last change whose
`created_at` is at or before it" (the latest `created_at`, then the highest id), found with
one probe of `changes_created` (team lead, 2026-11-13, after the owner's efficiency
question: the probe by id walked back over every change made since, so its cost grew with
the time since the moment; the index costs one more index entry per change); from there,
change ids order everything. Under concurrent transactions `created_at` is each
transaction's start, so this can leave out a change with a higher id whose `created_at` is
also at or before the time. The path is resolved through today's links, as `GET
/v1/changes` does. The rule everywhere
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
- `GET /v1/files/{path}?at=` serves that version's own content (its inline bytes or its chunks), with
  `ETag "{node_id}:c{change_id}:{first 8 hex of content_sha256}"`, so a merge into the version
  changes its tag. `If-Match` and `If-None-Match` work on it as on a live file's tag; the
  server has no `If-Range` yet, so a client that resumes a `Range` read checks the tag
  itself. `Range` works as for live files (there is no presigned redirect any more: every file streams through the server). The `Content-Type` is
  guessed from the version's path, since a version keeps no media type.
- `GET /v1/stat?path=&at=` answers the entry as it was: path, size, hash, the version's start
  change, its `updated_at`, actor and op.
- `GET /v1/list?path=&at=&cursor=&limit=` is the **point-in-time view** of a folder, one level:
  the files directly in `path` at that moment (their answering versions, read from `versions` by
  `parent_path` through `versions_parent`), each with its version's start change, size and
  hash, and the folders directly in `path` at that moment (rows of `folder_versions` by
  `parent_path` that started at or before N and had not ended at N; section 5, "Folder
  versions"). It reads only the folder's direct children and their versions, never the
  subtree, and derives no folder from deeper rows. It is refused with
  "history starts at <time> under <folder>" if N is earlier than the `history_since` of the
  anchor that governs `path` now, of any anchor between it and `path` (`path` included), or
  of any anchor below `path` whose history is on now; with "history was off from <time>" if
  N is later than the `history_until` of an anchor between the governing one and `path` that
  no later start on that chain (by N) followed (team lead, 2026-11-13: an inherit anchor keeps
  the stamps of its own off period), or than the `history_until` of the anchor that governs
  `path` when history is off there now; and with "no history is kept for <folder>" if the
  governing anchor is not on now and has no `history_until`. So a view is never partial. Links are not shown (they have no versions);
  an anchor shows as a folder while entries were under it.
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
undelete. It gets back the ACL that governed it, or inherits where that opens it to nobody new
(`2026-12-27-restore-keeps-acl-and-file-removal.md`). A restore to `to` while the source file is live is a copy and gets a new node, whose
`restore` change's context names its source. A taken path is `already_exists` (409) unless `to` names another path or `overwrite` is set. `if_match`
makes it conditional on the live file at the destination. The restored file reuses the
version's content: its manifest (a copy of its chunk ids, so the restored file shares the
chunks, with no pending upload) or its inline bytes, copied in the write transaction. Restored
inline content stays inline whatever the current inline limit, so a restore never calls S3. That
transaction locks the source version `FOR SHARE` and re-reads it (gone: `not_found`); that held
row is what makes copying its ids safe (section 3, "Shared chunks"). So no S3 call runs for a
restore. A
restore with the live file's hash makes no version. A file at the destination that is not the
source file is the taken path; the source file itself is written in place. An undeleted file's
version number restarts above every one it had (one more than its newest change id, which
bounds them), so an `ETag` from before its delete never names it. For a file,
`if_unchanged_since` refuses with `version_conflict` when any change at the destination path
(to it, or away from it: a move out) has a larger id. A restore whose source file is live and
is not the destination file (a copy, or an overwrite of another file) also locks the source's
node row `FOR SHARE`, in the node-row step: the destination's and the source's rows in node-id
order, before the source version. Otherwise a save or move of the source, which holds its node
row and then updates that version, and the restore, which holds the version `FOR SHARE` and
then wants the node row, would deadlock; and two copies in opposite directions take the two rows
in one order. The `restore` change's context names the source file and version
(`source_node_id`, `source_change_id`). A reader of the destination sees these ids in the change
log even when it cannot read the source (accepted in the final review: ids only, never the
source's path or content). A restore takes no `Idempotency-Key`.

**Folder.** One transaction, all or nothing, under an exclusive path lock on the folder and
shared locks on its ancestors (as a folder move). The restore compares the view at `at` with
the folder now:

- Inside folders versioned now: changed files are written back, deleted and moved-out files
  return, files that did not exist at `at` are deleted (delete versions, so recoverable). Every
  file there has a live version (section 1), so nothing without a version is deleted.
- In a folder not versioned now: a file returns only where the path is free; no file is deleted
  or overwritten.
- Anywhere: if a link, an anchor, a folder (nodes below the path), or, in a folder not versioned
  now, a file takes a path the view needs, the whole restore refuses as `already_exists` (409) naming the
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

A folder restore has no copy step. Under its path locks it computes the view and the folder
now, then locks, in the lock order: every destination node row (including the rows it will
delete), the source versions `FOR SHARE`, then the folder locks. These sets are supersets of
what each file needs, so the per-file writes take no lock again; it writes everything in the one transaction, each file as a file restore
does, and updates the folder rows once at the end. No S3 call runs.

Defaults set when the folder restore was built:

- **Which branch.** A path where no file answers at `at` is restored as a folder. A folder
  answers when it is the root, has a folder row open at `at`, or is a folder now (an
  anchor, or entries below it; a file there is not) with a non-empty view; otherwise
  `not_found`, checked before the period. The folder must be shown to the caller
  (section 7) before the period check. `to`, `overwrite` and `if_match` are for a file: a folder restore given one
  answers `invalid_request`.
- **The view** is the whole subtree at `at` (`at::view_all`), filtered as a point-in-time
  view: each file by its current access, and no file under a folder that is gone now unless
  the caller reads that folder's `ended_carrier` (fail closed). A live file the caller
  cannot read is never deleted or replaced; one on a path the view needs refuses the
  restore without being named. A file whose content equals the view's is not written.
  A folder live now hides nothing itself, so a restore may return a file (readable by its
  own access) into a live folder that `list?at=` of its parent would not name.
- **Moves inside the folder.** Deletes run first; a file the view needs whose node this
  restore deleted (it moved inside the folder) comes back as itself, as an undelete. A
  source live elsewhere is copied (a new node). Free paths are listed as `returned`.
- **What takes a path.** A link or an anchor at it, a file that stays (in a folder not
  versioned now, or hidden), an entry that stays below it, or a file or link that stays
  above it inside the folder. Files the restore deletes do not count.
- **The folder rows** start and end as of the restore's last change.
- **A deleted restricted folder.** A deleted folder that had its own ACL comes back with it when its
  path is free; otherwise its files get copies of the ACL
  (`2026-12-27-restore-keeps-acl-and-file-removal.md`). No other anchor is restored.
  The caller must already read the folder's `ended_carrier` (to be shown the view) and have
  write access on the parent's carrier (to write the files there).
- **Links are never touched**: a file the restore would delete that a link targets refuses
  the whole restore (`already_exists`), naming only the links the caller sees, with the hint
  to remove or retarget them first.
- **Order of refusals** after the plan: write access on every carrier touched (`forbidden`),
  then taken paths (`already_exists`), then the cap (`too_large`), then, after the row
  locks, incoming links. `if_unchanged_since` walks the change log from that id.
- A source version gone before its lock answers `not_found`. A view of more than
  `limits.max_subtree_nodes` files, or that many entries under the folder now, is
  `too_large` (without a count, which would include hidden files), as is more than
  `limits.history.max_restore_files` files to write, return and delete.

### 10. Purge

`POST /v1/history/purge {path, before?, dry_run?}` (`fs:admin`). It removes the versions whose
`path` is at or below `path`, or whose node's current path is (so a file's own past follows it),
that started before `before` (a change id or a timestamp; default: all), and the ended
`folder_versions` rows at or below `path` that started before `before`. It never removes the
version `nodes.history_change_id` names (the file's newest version) or a folder row that has not
ended: a purge removes the past, never the present. It locks node rows, then version rows, as expiry does, and waits rather than skips. A path filter can remove versions from
the middle of a file's history (a file that moved through the folder); every version holds its
own content, so the others are not affected. Removal is the same `versions::release` as
expiry: delete the rows, clear pointers that named them, queue the chunk ids that left, in the
same transaction. Over
`limits.max_subtree_nodes` versions it refuses with `too_large`, and the message suggests a
subfolder or `before`. The cap counts versions, not nodes: the candidate scan of a purge of `/`
reads every node id of the tenant (to find the versions whose node's current path is below
`path`) before the cap applies. One `purge` audit row on `path` (admin-only), its context with the count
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
turns history on (30 days) for the tenant, at its root `/` (an anchor at the folder the suite
works in would create that folder, and the suite refuses a folder that already exists), and
the header records it with its window. It
combines with `--profile`. The speed check is one `run.sh --profile cloud-like` (unversioned) and
one `run.sh --profile cloud-like --versioned`, each under a hard timeout, at the end of the
work. The unversioned "before" is the speed-fast run above; it is not rerun. No remote-mount run.

### 13. Docs

- Server spec (`docs/specs/2026-10-23-mindmount-server-design.md`): data model (`versions`,
  `object_uploads`, `object_deletes`, `nodes` columns; `blobs` and `snapshots` gone; chunked
  storage then replaced the key columns by `chunk_ids`), "Blob lifecycle" rewritten as "Content
  storage", "History access", the API tables, "Background
  jobs", invariants 5 and 7.
- README: history, the CLI commands, the scopes, the config keys.
- CLI spec command tables.
- AGENTS.md crate table ("snapshots" → "history").
- Mount spec and mount README: remove any "snapshot" wording.
- Glossary: the terms of decision 16, each in the task that introduces its code; "Snapshot",
  "Sweep", "Retention" and the snapshot parts of "Admin", "Anchor", "Change", "Blob", "Read
  rule", "Restore", "Tenant settings" and "Upload rule" are rewritten or removed there.

## Error handling

- `too_large`: a policy change that versions files below an anchor with over
  `max_subtree_nodes` entries below it; a folder restore
  over its cap; a purge over `max_subtree_nodes` versions.
- `already_exists` (409): a file restore onto a taken path without `to`/`overwrite`; a folder restore that
  needs a path a link, an anchor, a folder or an unversioned file takes (the message names the
  visible paths).
- `version_conflict` (412): `if_match` or `if_unchanged_since` fails.
- `not_found`: nothing at that path at that moment, or the caller may not see it; a restore
  whose source version went (expired or purged) before its write transaction locked it.
- `invalid_request`: `at` is neither a change id nor a timestamp; `window_days` out of range or
  given without `"on"`; a folder view or folder restore at a moment its history did not cover:
  before a history start under it ("history starts at <time> under <folder>"), after history
  was turned off there ("history was off from <time> under <folder>"), or where history was
  never on ("no history is kept for <folder>").
- `unavailable`: a write whose pending upload was already queued (retry); a locked write the database
  ended in a deadlock or a serialization failure on each of its 3 attempts (each attempt runs
  the whole transaction again; a batch item's deadlock runs the whole batch again).
- A failed object delete is retried with backoff and never surfaces to a client.

## Testing

All server tests are modules of `crates/mindmount-server/tests/it/`.

- **The invariant checker** (`tests/it/history/invariant.rs`), written with the first version
  code: every version in its window except a delete version has its own content (inline bytes,
  or a manifest); each chunk object under the tenant prefix (listed in RustFS) is held by at
  least one node or version, or is an `object_uploads` or an `object_deletes` row (the same
  comparison as `chunks check`, made by the test helper `assert_every_chunk_accounted_for`);
  every chunk a node or a version holds exists
  in the bucket; every live file whose resolved policy is on has a pointer naming a version
  that is not ended; every live folder whose parent is versioned now has an open
  `folder_versions` row, and no ended row of such a folder has a live entry under it; and, from the
  read-past code on, every read `?at=` that the test's model knows returns the model's bytes,
  and a moment the model marks as ended answers `not_found`. Every hand-written history test
  calls it after each step.
- **The random driver** (`tests/it/history/random.rs`), seeded with `rand`: sequences of save,
  same-minute save by the same and another actor, move in, out and within (versioned and
  unversioned), folder move, delete, file and folder restore, policy on, off, inherit, removal
  and window change (nested anchors included), folder create (the first file in a new folder),
  folder move and folder delete, expiry pass, purge, delete-worker pass, and a two-session step
  (a restore and the expiry of its version; two last deletes in one folder; a create racing
  the last delete), against a model; the checker after every step. A fixed list of seeds runs on every
  `cargo test` (about one existing module's cost); `MINDMOUNT_HISTORY_SEEDS=<n>` runs more by
  hand. A failure prints the seed and its steps. Time moves by a test-only SQL helper that
  shifts stored timestamps back, run in the test crate as the container's owner role; nothing
  test-only goes into the server.
- **One or two hand-written tests per rule**, each covering its rule fully: content per version
  (an inline save copies its bytes; a large save shares the unchanged chunks and the old
  chunks stay with the previous version; a chunk's object is deleted only once no row holds its
  id; a delete leaves the chunks on the version); ending the newest version (a save or delete after history is turned off,
  move out then save); the races on shared chunks with two sessions (a restore or a copy racing
  the release of its chunks, and expiry racing a save: content is never lost, the object
  survives or the write fails cleanly, also for restore); folder versions (start and end, a folder move, the two "last file
  leaves" races with two sessions); every new version
  takes the pointer (save, rename, save: a read after the rename returns the content then); the
  merge (same actor and minute; another actor; next minute; into a create, a restore or a
  baseline from an earlier minute: never; after the policy is turned off: never); same-hash
  save; baseline at turn-on and its cap; newly versioned files from `inherit` or removal of an
  `off` anchor; history start of an override under an `on` ancestor; a moved-out file whose new
  folder is turned on (resumed, and with a change since: baseline); a read at a moment after a
  state ended (no history, never the older content); window change; expiry (a moved file's
  newer versions with a shorter window expire first and the older ones keep their content; a
  chunk the live file still holds is kept by the worker's check; a writer holding the node during the pass); the pending upload (heartbeat until commit; a row the worker queued before the commit
  makes the write fail); edit of a large text file; the delete worker (grace, lease, backoff,
  not found); scopes and the current-carrier check on every history route (a version written
  under a hidden carrier shows once the file moves to a readable folder); file and folder
  restore (manifest reuse, conflicts, cap, `if_unchanged_since`, unversioned subfolder);
  purge (keeps the present, `dry_run`, objects queued, a file that moved through the purged
  folder keeps its earlier content); batch items in versioned folders.
- `query_plans`: the expiry pass, the point-in-time file lookup, `list?at=` with its carrier
  filter (with about 50,000 versions and deep `folder_versions` rows under `docs/sub/`,
  `list?at=` of `docs` reads only direct
  children through `versions_parent` and `folder_versions_parent`, with a bounded row count), a
  deep write's ancestor folder statement (index only), the version list and the delete
  worker's claim, on the large data set.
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
