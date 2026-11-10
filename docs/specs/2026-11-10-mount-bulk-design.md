# Mount bulk work (dependency installs): design

**Status:** draft, 2026-11-10, awaiting review.
**Work items:** `MT1`, `MT2`, `MT3`, `MT4`, `MT5` (see `2026-11-10-v0.1-roadmap.md`).
**Depends on:** `B1` (all items); `S2` and `S3` (`MT3`); `MT2` (`MT3`); `MT1` (`MT2`, see
"Roadmap corrections"); `MT1`, `MT3` and `MT4` (`MT5`).

This spec changes the mount spec (`2026-10-24-agent-fs-mount-design.md`); each item lists the
sections it rewrites. `MT4` also changes the server.

## Problem

The mount behaves correctly for a dependency install and is 20–400× slower than local disk
(report section 6, AWS t4g, 2 vCPU; `npm` offline from a warm cache; 474 packages, 10,145
files in 1,400 folders):

| Step | Local | Mount | Mount requests |
|---|---|---|---|
| `npm ci` | 5.1 s | 110.1 s (22×) | 40,128: 10,145 `PUT`, 29,983 `stat` |
| `npm install` after the bump | 2.3 s | 48.3 s (21×) | 17,034: 2,008 `PUT`, 1,985 `DELETE`, 130 `move`, 12,587 `stat` |
| `npm install` again, no change | 2.1 s | 40.4 s (19×) | 14,395: 1,775 `PUT`, 1,773 `DELETE`, 46 `move`, 10,534 `stat` |
| `rm -rf node_modules` | 0.3 s | 120.8 s (400×) | 26,354: 10,166 `DELETE`, 15,365 `stat` |
| `cp -r` the tree in | 3.0 s | 243.3 s (81×) | 43,754: 20,269 `PUT`, 23,485 `stat` |

(`target/bench/mount-npm.log` has the same counts per route; `rm -rf` also sent 344 `list` and
479 `read-batch`.) The causes, in the code:

1. **A `stat` for every new name.** `MountCore::lookup` (`core/lookup.rs`) asks the server about
   any name that is not a local entry (`local_entry`), through `fetch_meta` → `fetch_record`
   (`core/mod.rs`). That includes names inside a folder this mount made a moment ago with
   `mkdir` (`core/namespace.rs`, `fn mkdir`, `Origin::LocalFolder`): the folder cannot hold
   anything this mount did not put there, yet every `open(O_CREAT)` and `mkdir` in it costs a
   `404`. The report counts about 3 `stat`s per new file.
2. **Two `PUT`s per exclusive create.** `create_exclusive` (`core/write/open.rs`) claims the
   name with an empty `PUT` (`WriteCondition::IfAbsent`) at `open`, and the content follows at
   `close`. `cp` creates with `O_CREAT|O_EXCL`, hence 20,269 `PUT`s for 10,145 files.
3. **One request per file.** `flush` → `save_handle` → `commit` (`core/write/release.rs`,
   `core/write/upload.rs`) sends one `PUT` per closed file, and `unlink` one `DELETE`. The
   server's `write-batch` is never used by the mount, and there is no batch delete. A single
   `DELETE` is about 15 statements, 7 ms (report section 4).
4. **No symlinks.** The adapter answers `symlink` with `EPERM` (`adapter.rs`, `fn symlink`;
   spec "Links"). Plain `npm ci` fails on `node_modules/.bin/*`; the report ran with
   `--no-bin-links`, and then every install "changes" 28 packages to the same version to repair
   their missing `.bin` links: the "no change" install rewrote 1,775 files.
5. **Folder times read 1970-01-01.** An implicit server folder has no row and no times
   (`EntryMeta::implicit_dir`, `agent-fs-proto/src/types.rs`), and `attr::mtime_of` maps a
   missing `modified_at` to `UNIX_EPOCH`. Local folders and the `.`/`..` entries use
   `local_attr`, which answers `SystemTime::now()` on every call, so their time changes with
   each `stat`.
6. **The defaults reject the workload.** `DEFAULT_REJECTED_NAMES` (`names.rs`) refuses
   `node_modules`, `.venv`, `.git` and others with `EPERM`. The report lifted the list for its
   runs only.

Already in place, and kept: `READDIRPLUS` is always on (`adapter.rs`, `fn init`) and every
listed entry stores its metadata record (`core/dir.rs`, `push_listed` → `record_meta`); an own
upload stores its answer (`after_upload` → `apply_own_change(OwnChange::Wrote)`). `MT1`'s
"prime attributes from listings" therefore adds only what is listed under `MT1` below.

## Goals

The roadmap targets this spec owns (report numbers, t4g; measured with `B1`'s
`docker/mount-bench/run.sh` on its production-like profile):

| Measure | Today | Target | Items |
|---|---|---|---|
| `npm ci` through the mount | 110.1 s, 22× local | 5× local | `MT1`–`MT5` |
| `rm -rf node_modules` through the mount | 120.8 s, 400× local | 10× local | `MT3` |
| `cp -r node_modules` through the mount | 243.3 s, 81× local | 10× local | `MT2`, `MT3` |

And from gate `G1`: `npm install` after a bump and `npm install` again each at most 5× local,
plain `npm ci` (with bin links) completing without errors.

This spec's own checks, so each item can be judged alone:

- `MT1`: no `stat` for a name looked up inside a folder this mount created, while that folder's
  knowledge is fresh. `npm ci` sends at most 10 % of today's `stat` count (2,998).
- `MT2`: `cp -r` sends one upload per file (today two).
- `MT3`: `npm ci` sends no single-file `PUT` for files up to the batch item size; `rm -rf`
  sends no single-file `DELETE` once more than one delete is queued.
- `MT4`: plain `npm ci` (bin links on) succeeds; the "no change" install changes 0 packages.
- `MT5`: a default-configured mount runs the `B1` npm scenarios.

## Non-goals

- A local storage layer or an inode model on the server (roadmap: keep path keys).
- Folder delete without per-row triggers (`F1`), folder move without the subtree in memory
  (`F2`), large-file appends (`L1`).
- Hard links, special files, stored modes or owners, executable bits (unchanged non-goals).
- Recovering queued saves after a crash of the mount process (see `MT3`, "Crash").
- The macOS NFS adapter (`N1`); this spec only keeps `MT1` and `MT3` free of kernel types so
  `N1` can reuse them.
- Any change to `act`, identity or telemetry; the mount sends no telemetry.

## Design

### MT1: Mount metadata

#### Own folders

A new kernel-free module, `core/own_folders.rs`, keeps an **own folder** record for each folder
this mount created with `mkdir`:

| Field | Meaning |
|---|---|
| `names` | The children this mount knows the folder has on the server or locally |
| `complete_since` | The send time of the request that last proved `names` complete |
| `foreign` | `true` once a listing showed a name this mount did not create |
| `last_own_change` | When this mount last created, removed or renamed a name in it |

Rules:

- **Start.** `mkdir` already proves the folder absent with one `stat` (`fn mkdir`); a folder
  that did not exist at that request's send time `T` had no children then. The record starts
  with `names` empty and `complete_since = T`.
- **Own changes keep it complete.** `apply_own_change` (`core/own_changes.rs`) is the single
  place every own change passes through; it adds or removes the child name in the parent's
  record (create, upload of a pending create, unlink, rename into or out of the folder, `mkdir`,
  `rmdir`, `symlink`), and a folder rename moves the records below it to the new paths.
- **A name it does not list is absent while the record is fresh:** `fetch_meta` consults the
  parent's record before `fetch_record`. When `now − complete_since` is below
  `metadata_freshness` (1 s) and the name is not in `names`, the answer is `Ok(None)` with no
  request. Every caller of `fetch_meta` gains it at once: `lookup`, `mkdir`'s name check,
  `rename_target`, `unlink`, and the new `symlink`. `lookup` returns
  `Lookup::NotFound { cache_for }` with `cache_for` the record's remaining freshness, at most
  `negative_ttl`, so the kernel never caches the absence past the window.
- **Renewal costs one `list`, not one `stat` per name.** A lookup miss in an own folder whose
  record has expired lists the folder (`list_server_folder`) when `names` holds at most one list
  page (1,000 entries), else falls back to `stat`. A complete listing sets `names` to the
  listed names plus the mount's local children and `complete_since` to the first page's send
  time. A folder with no server entries yet (still local) lists as empty, which also renews it.
- **Uncertain outcomes end completeness.** An own request inside the folder whose outcome is
  unknown (timeout, `5xx`, lost response; `outcome_unknown` in `core/write/upload.rs`) sets
  `complete_since` to the past, so the next miss renews it.
- **End.** The record is dropped when the folder is removed or replaced, when the inode table
  forgets it, and 120 s after `last_own_change` (the metadata records' pruning age, `meta.rs`).
  A listing that shows a name this mount did not create sets `foreign` (used by `MT2`); the
  record still serves lookups. A restart forgets every record.

Why this keeps "Freshness across mounts" correct: today a real `404` is cached by the kernel for
1 s, and changed content and attributes may be 1 s old. An own folder answers "absent" only
within 1 s of a request that proved it, so a name another mount creates inside it is found by
a lookup at most `metadata_freshness` later, the same bound. `opendir` still re-lists every time,
so new names from other mounts show in listings at once, as today. The rule "a listing never
answers not found for a name that was not looked up" stays true for every other folder; only
own folders use their listings this way, because only for them does the mount hold every own
change that could have added a name.

#### Attributes primed from answers

Kept as is: listings and subtree reads store records, `READDIRPLUS` hands them to the kernel.
Added: `MT3`'s batch answers carry one `EntryMeta` per item and are stored exactly as a single
upload's answer is (`after_upload`), so a file saved in a batch needs no `stat` afterwards.

#### Folder times

The mount decides folder times; the server stays as it is. Rules:

| Folder | `mtime` and `ctime` shown |
|---|---|
| Anchor (a folder row) | The server's `modified_at`, as today |
| Implicit server folder, unchanged by this mount | The mount's start time |
| Any folder this mount changed a name in (create, unlink, rename in or out, `mkdir`, `rmdir`, `symlink`) | The time of the latest such change |
| A folder made by `mkdir` | Its `mkdir` time, then as the row above |

The time is stored on the folder's inode (`inodes.rs`, `Inode`) so every answer (`getattr`,
`lookup`, `READDIRPLUS`, the `.` and `..` entries in `opendir`) reports the same value until the
next own change; `local_attr`'s `SystemTime::now()` is no longer used for folders. The change
time is taken when the operation happens, not when its request is sent (relevant under `MT3`).

Why not server-side times: an implicit folder has no row, so a derived time would be an
aggregate over its children or subtree, computed in every `stat` and once per implicit child in
every listing, against `S1`'s 5 ms list target. It would also be wrong where POSIX defines the
time: a delete or a move out does not leave a newer `modified_at` behind. Storing a row per
folder is the anchor model, which carries ACLs and needs `fs:admin`. Costs of the mount-side
choice, stated in the spec: folder times differ across mounts, and an unchanged implicit folder
shows a new time after a remount (files already differ across mounts, spec "Times of a pending
change").

#### Mount spec changes (MT1)

"Metadata" (the not-found rule, own folders), "Freshness across mounts" (own folders' lookups
are at most `metadata_freshness` late), "Folders" (folder times), "Configuration" (no new key:
the window is `metadata_freshness_ms`). README "Mount": folder times.

### MT2: Exclusive create without the empty upload

Today an exclusive create (`OpenMode::exclusive`) is claimed on the server at `open`, because
only the server can make `O_EXCL` exclusive across mounts. Lock files depend on that. `cp`,
`mkstemp`, Python's `"x"` mode and pjdfstest use the same flag without needing it across
mounts.

**Rule.** An exclusive create in an **own folder** (`MT1`) whose record has `foreign == false`
is created like a plain create, with no request: `create_local` (`Origin::PendingCreate`), saved
by its first upload with `If-None-Match: *` (`WriteCondition::IfAbsent`, the condition plain
creates already use). Anywhere else, the claim `PUT` stays as today.

Why own folders: a lock-file protocol needs two writers to agree on a path in a folder both
already know. A folder this mount created and in which no other writer's name has appeared is
not such a folder; once a listing shows a foreign name, other writers are active there and the
claim comes back. `cp -r` and `npm` write into folders they just made, so they get one upload
per file.

**Semantics for the creating process.**

- Within this mount, exclusivity is local and immediate: `create` returns `EEXIST` when
  `local_entry` or the own folder's `names` already hold the name. A second `O_EXCL` open from
  any process on this mount fails at once, as before.
- `open` returns without a request. The file then behaves as a plain create: readers on this
  mount see its buffer, `fsync` uploads it, and a file not written before its last close is
  saved at release (spec "When uploads happen").
- **Across mounts** (another mount created the same path in the same window): the upload's
  `If-None-Match: *` fails with `412`. The save is lost under the existing "Lost saves" rule:
  `ESTALE` from `close`/`fsync` (or, under `MT3`, a late failure), a line in
  `/.agent-fs/errors` with the other version's author and time, nothing overwritten. The local
  inode becomes an orphan and the next lookup shows the other mount's file under a new number.
- **Times.** `create` answers with the local change time, and after the save that version keeps
  it (`files.remember_saved_change`, already used for plain creates), so `getattr` reports the
  times the create reply carried. This is the pjdfstest rule from `CLAUDE.md`'s gotchas;
  pjdfstest's working folder is a server folder, so its top-level creates still take the claim
  path, and its creates inside folders it made take the new one. Both must keep the baseline.
- A rename of such a file first uploads it (`upload_pending_create`, as for plain creates), so
  the editor-style save with `mkstemp` drops from 3 to 2 requests.

**Config.** `exclusive_create_claim`: `"outside-own-folders"` (default) or `"always"` (today's
behaviour everywhere, for deployments whose agents coordinate through lock files in folders
they create).

#### Mount spec changes (MT2)

"Creating" (exclusive create), the request-count table (`cat a > new` and `mkstemp` rows),
"Errors and failures" (`412` on a deferred exclusive create is a lost save, `ESTALE`). README
"Mount": exclusive create, the new key.

### MT3: Group commit

A new kernel-free module, `core/commit_queue.rs`, holds a **commit queue** and a committer task.
Closed files and unlinks enter the queue; the committer sends them as `write-batch` and
`delete-batch` requests. `N1` reuses it unchanged: its NFS `COMMIT` maps to the queue's
`flush_and_wait`, and nothing in the module names FUSE.

#### What the server must provide (S2, S3)

The design assumes these from `S2` and `S3`; if their spec differs, that spec or this one must
change before `MT3` starts:

- `write-batch` with a per-item mode (`atomic: false`): each item is applied or refused on its
  own, and the answer has one result per item, in request order: an `EntryMeta` (with ETag and
  `content_sha256`) or an `ApiError` (`item_index` set).
- Per-item conditions by **ETag**: `if_match` (an ETag) and `if_none_match: "*"`. Today's
  `WriteBatchItem::if_version` does not pin the node id, so a file deleted and re-created at
  version 1 would match.
- Binary item bodies (the mount uploads files, not only UTF-8 text).
- `delete-batch` with per-item `if_match` and per-item results; an item whose file is already
  gone answers `not_found` (the mount treats it as done).
- An `Idempotency-Key` per batch request, replaying each item's recorded result on a retry, as
  single writes do today (spec "Server and client changes", item 6).

#### What enters the queue

| Event | Today | With `MT3` |
|---|---|---|
| `flush` (each `close`) of a written file up to `group_commit_item_max_bytes` | `commit` at once, error to `close` | queued; `close` returns 0 |
| Save left to the last `release` (plain create, `O_TRUNC`, `truncate`, no write) | `commit` at release | queued at release |
| `unlink` of a server file or symlink | `DELETE` at once | local checks, then queued; `unlink` returns 0 |
| A file larger than the item size, an append-only buffer, a buffer with an unsettled upload (`state.pending()`) | — | unchanged: committed at `close` as today |
| `fsync` | `commit` | see "fsync" |
| `rename`, `mkdir`, `symlink`, `setattr` | at once | at once (renames drain first, see "Ordering") |

A queued upload is keyed by inode and holds a share of the file's write state, so `release`
does not discard it (`release_write`'s "discarded at the last close" path applies only to
buffers that are not queued). The path is read from the inode table when the batch is built, so
a local folder renamed meanwhile needs nothing more. A later `close` of the same file coalesces
with the queued item. Reopening a queued file joins its write state as today, and readers on
this mount read the buffer ("Within one mount, a reader sees unsaved writes").

A queued delete is keyed by path, with the base ETag `unlink` computes today. Until it is sent,
the path answers "absent" locally (the inode is detached as now, and the queue is consulted
before `fetch_meta`), so `rm -rf` and later lookups never see the file.

Coalescing per path, in queue order:

- upload of a pending create, then unlink: both dropped, no request (as `unlink` does today for
  `Origin::PendingCreate`).
- upload of a server file, then unlink: the upload is dropped; the delete keeps the base ETag.
- delete, then a new create at the same path: both kept; the delete is sent first.

#### When a batch is sent

A **round** starts when any of these holds and fewer than `group_commit_batches_in_flight`
rounds are in flight:

| Trigger | Default key and value |
|---|---|
| The oldest queued item has waited the window | `group_commit_window_ms = 20` |
| The queue holds a full batch of items | `group_commit_max_items = 1000` (the size `S2` and `S3` measure) |
| The queued uploads' bytes fill a batch | `group_commit_max_batch_bytes = 8388608` |
| An `fsync`, `fsyncdir`, rename drain, `rmdir` drain or shutdown asks for it | — |

Items arriving while a round is in flight wait for the next round, so a fast writer gets large
batches and a lone save waits only the window. A round of a single item is sent as today's
single-file `PUT` or `DELETE` (the editor-style save keeps its request count). A round sends its
`delete-batch` first, then its `write-batch`. Items whose path is in an in-flight round wait.
`group_commit_window_ms = 0` turns group commit off (every item is committed at `close`, as
today).

#### Locks

The committer follows "Lock order" without blocking anyone it could deadlock with:

- For each upload item it **tries** the path pass (`RenameGate`, new `try_pass`) and then
  **tries** the InodeLock. An item whose pass or lock is busy (a rename at or above it, an open
  or a save of that file) stays queued for the next round. So the committer never waits for a
  pass while holding one, which the existing rule forbids.
- It holds the passes and InodeLocks it took while the round is in flight, and applies each
  item's result under them (`after_upload` and `apply_own_change`, as a single upload does).
- Delete items need no InodeLock (their inodes are detached); they are protected by the
  per-path ordering above.

#### Ordering with renames and rmdir

- **Rename.** A rename already locks its source, its target and the files being written below
  the source (`fn rename`, `writers_below`). Before it sends the move, it **drains**: every
  queued item whose path is the source, the target, or below either (uploads and deletes) is sent
  in one round, using the guards the rename holds (a rename's own saves take no pass, as now),
  and the rename waits for it. An item that fails there fails the rename with its errno, as
  `settle_pending_upload` does today. A rename of a local folder (`RenameSource::LocalFolder`)
  sends nothing: its queued items follow their inodes. npm's 130 moves stay single moves.
- **rmdir.** Today `rmdir` of an implicit server folder returns `ENOTEMPTY` (`fn rmdir`), and
  after `rm` of every file the server still has them until the deletes land. With `MT3`, an
  `rmdir` succeeds without a request when the folder's last complete listing (or its own folder
  record, `MT1`) is younger than `metadata_freshness` and every server entry in it is now a
  queued or completed delete of this mount. The folder is then forgotten as
  `forget_vanished_folder` does. Otherwise `rmdir` drains the queued items below the folder and
  then runs today's check.
- **No folder delete for `rm -rf`.** Replacing the queued file deletes of a folder by one
  `delete-folder` is rejected: `delete-folder` has no condition, so it would also remove files
  another mount wrote there that this mount never saw, where the per-file `If-Match` deletes
  leave them. It would also not be faster: a folder delete pays the same per-row trigger cost
  (report section 3: 0.46 s for 1,000 files against `S2`'s 0.5 s target for 1,000 deletes).

#### fsync and close

- `close` returns 0 once the file is queued. Errors known locally (a lost buffer, `EFBIG`, a
  late failure of this file, below) still return at `close`.
- `fsync` of a queued file starts a round now (the round takes whatever else is queued) and
  waits for that file's result; it returns the item's errno. `fsync` of a file not queued
  commits it as today.
- `fsyncdir` (fuser `Filesystem::fsyncdir`, today unimplemented) drains every queued item at or
  below the folder and returns the first failure among them, else the first unreported late
  failure below the folder.
- The plan checks whether fuser delivers `FUSE_SYNCFS`; if it does, `syncfs` drains the whole
  queue the same way. If not, the README says to use `fsync`.

#### Late failures

An item that fails after its `close` or `unlink` returned is a **late failure**:

| Result | Effect |
|---|---|
| `412` on an upload | A lost save ("Lost saves"): the buffer is discarded, a line in `/.agent-fs/errors` with both versions, the inode's state marked lost so its open handles get `ESTALE`. A deferred exclusive create (`MT2`) becomes an orphan. |
| `412` on a delete | The file changed elsewhere and was not deleted. A line in the errors file; the path's local "absent" note and records are dropped, so the next lookup shows the file again. |
| `404` on a delete | Done (already gone). |
| `403`, `409`, `400`, `413` | Not applied; the item is dropped, the change discarded, a line in the errors file. |
| `5xx`, timeout, lost response | Kept queued under the same batch key and retried with exponential backoff (100 ms doubling, capped at 30 s, with jitter). The batch is retried as a unit with the same items; an upload whose answered `content_sha256` differs from what was sent was a replay of an older attempt and is queued again (the existing `Attempt::outcome` rule). |

Each late failure is also kept as a **marker** on the file (by inode, and by path for deletes)
until it is reported once: the next `close`, `fsync` or `fsyncdir` that covers it returns its
errno (`ESTALE` for a conflict, else the mapped errno). Markers are dropped after 120 s. The
status file gains `queued_commits: <items>/<bytes>` and `late_failures: <count since start>`.

#### Bounds

| Bound | Default key and value | When reached |
|---|---|---|
| Queued items | `group_commit_max_queued_items = 10000` | `close` commits that file at once, as today (errors to `close`) |
| Queued upload bytes (on disk, in the mount's `buffers/` folder) | `group_commit_max_queued_bytes = 268435456` | same |
| Largest file that is queued | `group_commit_item_max_bytes = 1048576` | larger files are committed at `close` |
| Rounds in flight | `group_commit_batches_in_flight = 2` | the next round waits |

Queued buffers are already on disk; memory per item is its path, key and ETag. A batch body
holds at most `group_commit_max_batch_bytes` in memory per round in flight.

#### Shutdown and crash

- **Shutdown** (`core/shutdown.rs`, `fn shutdown`): the queue is drained first, in rounds
  without the window, within the existing flush deadline (default 20 s), then the remaining
  dirty buffers are saved as today. Items not sent by the deadline are logged as "not saved
  before shutdown" and counted in the report.
- **Crash** (`SIGKILL`, a panic): queued items are lost, although their `close` returned. This
  is new: today only open, unsaved buffers are lost. The loss is bounded by the window, the
  rounds in flight and any backlog; the status file shows the backlog, and `fsync` gives
  durability as on a local disk. The work folder is removed by the next mount (the existing
  stale-sibling rule), so nothing is recovered.

#### Visibility to other mounts

A closed file appears on the server up to one window plus one round after its `close` (today:
at `close`). "Freshness across mounts" states this; `fsync` makes it immediate.

#### Client and remote

`agent-fs-client` gains `write_batch_items` and `delete_batch` with per-item results and the
batch key. `remote.rs` gains the request kinds `write_batch` and `delete_batch` (status file
counts and test holds).

#### Mount spec changes (MT3)

"When uploads happen" (queue, `close`, `fsync`, `fsyncdir`), "Lost saves" (late failures and
markers), "Lock order" (the committer's try-pass and try-lock, the rename drain), "Folders"
(`rmdir` after queued deletes), the shutdown paragraph under "Command", "Freshness across
mounts", "Status folder", "Configuration", "Non-goals" (remove "queued writes"), the request-
count table. README "Mount": the keys, the crash cost, `fsync` for durability.

### MT4: Symlinks

POSIX symlinks become a new node kind, `symlink`, separate from the admin-managed `link`.
A `link` names a server node by id (`nodes.target_id`), may carry `traverse`, and is resolved by
the server (`store/resolver.rs`). A symlink is a text the server stores and never interprets:
it may be relative or absolute, may dangle, and is resolved only by the kernel of whoever reads
it. Reusing `link` would make every symlink a server-resolved reference that can grant
traversal, which a symlink must never do.

#### Server storage

Migration (next free number, `migrations/000N_symlinks.sql`):

- add `nodes.symlink_target TEXT`;
- replace the `kind` check with `kind IN ('file', 'link', 'dir', 'symlink')`;
- add `CHECK (kind <> 'symlink' OR (symlink_target IS NOT NULL AND target_id IS NULL AND
  traverse IS NULL AND snapshots IS NULL AND content IS NULL AND blob_sha256 IS NULL))` and
  `CHECK (kind = 'symlink' OR symlink_target IS NULL)`.

The constraints in `0001_init.sql` are unnamed; the plan reads their generated names from the
schema before dropping the kind check. A symlink has `size_bytes` = the text's byte length,
`version` 1, the ETag of its node and version, its folder's carrier as `acl_node_id`, no
content hash and no snapshots.

Limits: the text is 1 to `limits.max_symlink_target_bytes` bytes (default 4095, Linux
`PATH_MAX` less the terminator), valid UTF-8, no NUL byte. Otherwise `400 invalid_request`.

#### API

- `NodeKind::Symlink` (wire `"symlink"`) and `EntryMeta::symlink_target: Option<String>`
  (omitted when absent), in `agent-fs-proto`.
- **Create:** `POST /v1/symlinks` (new route constant `SYMLINKS`), body
  `{ "path": "/a/b", "target": "../x" }`, `Idempotency-Key` honoured (kind "symlink"). Answers
  `201` with the `EntryMeta`. A taken path is `409 already_exists` (no overwrite: `ln -sf`
  unlinks or renames over the old entry). The usual `403`, `404` and `409 not_a_directory`
  errors for the folder path apply.
- **Read:** `stat`, `list`, `tree` and `read-batch` metadata carry `kind: "symlink"` and
  `symlink_target`; `readlink` needs no other request. `GET /v1/files/{path}` on a symlink is
  `409` with a new error code `is_a_symlink` (the server never follows one). In `read-batch` prefix mode symlinks appear only with `include_links_and_anchors: true`,
  so existing callers still get files only.
- **Delete:** `DELETE /v1/files/{path}` with `If-Match`, and `delete-batch` items (`S2`).
- **Move:** `POST /v1/move` moves a symlink like a file, and `overwrite` with `target_if_match`
  replaces one. A folder move rebases the symlink's path, never its text.
- **Path resolution:** a symlink in a middle segment obstructs like a file
  (`409 not_a_directory`). `POST /v1/links` refuses a symlink as its target (`400`).
- Versions: one version; `restore` refuses a symlink (`400`).

#### ACL, audit, search

- A symlink grants nothing. Creating one needs write on its folder, reading it read on its
  folder, as for a file; its text names no server path, so no access check involves the text.
  Concealment and RLS are unchanged (same table, same carrier rules).
- Audit rows use the existing ops: `create` (size = text length, no content hash), `delete`,
  `move`. No new `ChangeOp`, so `changes.op`'s check is untouched.
- `grep` and `glob` keep their `kind = 'file'` filters (`store/search/grep.rs`,
  `store/search/glob.rs`): symlinks are neither searched nor matched, as `grep -r` does not
  follow symlinks it meets. `delete-folder` removes symlinks below the folder and does not count
  them (`DeleteFolderResponse::deleted` counts files).

#### Mount

- `symlink(parent, name, target)` (`MountCore::symlink`, new, in `core/namespace.rs`): the
  checks `create` makes (read-only mount, virtual names, path pass, rejected names, parent
  writable), the name must be free (`local_entry`, then `fetch_meta`, so `MT1` answers it in own
  folders), then `POST /v1/symlinks`. `409` is `EEXIST`. A non-UTF-8 target is `EINVAL`. The
  answer goes through `apply_own_change(OwnChange::Created)`, and a local folder holding it
  becomes a server folder, as after an upload. Symlinks are created at once, not queued (`npm`
  makes one per package executable).
- `lstat`/`getattr`: `Kind::Symlink`, mode `SYMLINK_MODE`, size = the length of the text
  `readlink` returns. `readlink` answers from the record (`core/lookup.rs`, `fn readlink`).
- `unlink` and `rename` treat a symlink as a file (`rename_target` already does). `open` of a
  symlink never reaches the mount (the kernel follows it); `open_for_write`'s `ELOOP` stays.
- The adapter's `symlink` calls the core instead of answering `EPERM`. `link` and `mknod` stay
  `EPERM`.

#### The outside-root rule (H-2) for symlinks

H-2 forbids a server link from resolving on the mount host. A symlink's text is resolved on the
host by definition, which is what a `.venv` needs (`bin/python -> /usr/bin/python3`), and also
what an attacker who can write to a shared folder would use: a symlink
`notes.md -> /home/agent/.bashrc` planted by one principal makes another principal's agent read
or overwrite its own host file. Rule:

- A text **stays inside** the mount when it is relative, its `..` segments all come first, and
  there are no more of them than the symlink's depth below the mount root. Leading `..`s climb
  the real folders above the symlink, and every later segment either is a real entry in the
  mount or another symlink checked by this same rule, so resolution never leaves the mount.
  Such a text is returned as stored.
- Any other text (absolute, too many `..`, or `..` after another segment) **leaves** the mount.
  Under the mount option `host_symlinks`:
  - `"own"` (default): returned as stored when the symlink's `created_by` is this mount's
    principal, else rewritten like an out-of-root link,
    `[../…/].agent-fs/outside-root/<text without a leading slash>`, which always dangles
    (lookups below the status folder answer `ENOENT` before any `..` in the rest is reached).
  - `"none"`: always rewritten.
  - `"all"`: always returned as stored (single-principal deployments).
- The mount's principal is the token's `sub`, read from the token file as `status::token_expiry`
  reads `exp`; without a token file, the `modified_by` of this mount's first own write answer.
  Until it is known, no symlink counts as own.
- `getattr`'s size always equals the length of the text `readlink` returns.

#### Mount spec changes (MT4)

"Links" (symlinks next to server links, the rule above), "Non-goals" (symlink creation leaves
the list), "Permissions and modes" (unchanged modes), "Configuration" (`host_symlinks`). README:
"Mount" (symlinks), the server API section (`POST /v1/symlinks`, the new kind and field, the
`is_a_symlink` code), OpenAPI.

### MT5: Dependency folders allowed by default

**Gate.** `MT5` merges only when `B1`'s run on the production-like profile shows, with `MT1`–
`MT4` merged: `npm ci` at most 5× local, `rm -rf node_modules` and `cp -r` at most 10× local,
and the two `npm install` steps at most 5× local. The PR states the numbers before and after.

**New defaults** (`DEFAULT_REJECTED_NAMES`, `names.rs`):

| Name | Default after `MT5` | Reason |
|---|---|---|
| `node_modules`, `.venv`, `venv` | allowed | Agents install and run dependencies in place; the gate shows it works |
| `.git` | allowed only if `git clone` meets `G1` (see "Open questions") | `G1` measures `git clone` through the mount |
| `__pycache__`, `.mypy_cache`, `.pytest_cache`, `.tox`, `.cache`, `target` | rejected | Regenerable per-machine caches and build output: noise in a shared, audited, searched tree; their tools fall back quietly (Python skips bytecode) or are not agent workloads |
| `*.swp`, `*.swo`, `*~`, `.#*`, `4913` | rejected | Editor scratch, unchanged |

The `rejected_names` key and its semantics are unchanged; a deployment can still restore the
old list. Existing server entries with any name stay visible and usable, as today.

#### Mount spec changes (MT5)

"Rejected names" (the list and its expected effects), "Non-goals" (the dependency-folder line).
README "Mount" and "Mount limitations": the defaults, the costs of installs through the mount.

## Testing

Core tests run in `crates/agent-fs-mount/tests/it/` (one binary, modules), against the
testkit's Postgres and S3. e2e tests run in `docker/mount-e2e/tests/` (`run.sh`). The benchmark
is `B1`'s `docker/mount-bench/run.sh`.

### MT1

Core, new module `tests/it/own_folders.rs`:
- after `mkdir d`, lookups of 100 absent names in `d` send no request (`request_counts`);
- a name another client creates in `d` is found by a lookup once `metadata_freshness` has
  passed, and `opendir` shows it at once;
- an expired own folder renews with one `list`, then answers misses locally again;
- a lost response inside `d` ends completeness (next miss sends a request);
- a folder rename carries the record; `rmdir` drops it.

Core, `tests/it/dirs.rs`: folder times: an implicit folder shows the start time on every call,
an own create bumps the parent's time, `getattr`, `READDIRPLUS` and `.` agree, an anchor shows
the server time; nothing reports 1970.

e2e, `test_behaviour.py`: `mkdir -p a/b && touch a/b/{1..100}` costs no `stat` for the new
names (request counts from `/.agent-fs/status`); `stat -c %Y` of a folder is stable across calls
and moves forward after a create inside it. pjdfstest baseline unchanged.

### MT2

Core, `tests/it/write.rs`: an exclusive create in an own folder sends no request and its first
`close` sends one `PUT` with `If-None-Match: *`; a second exclusive create of the name on the
same mount is `EEXIST` at once; another client taking the name first makes the save `ESTALE`
with an error line; outside own folders, or with `"always"`, the claim `PUT` is sent at create
(existing tests `an_exclusive_create_of_a_taken_name_is_eexist`,
`an_exclusive_create_exists_on_the_server_at_once` move to a server folder);
`an_exclusive_create_answers_with_the_times_getattr_reports` runs in both kinds of folder.

e2e: `cp -r` of a 100-file tree sends 100 `PUT`s; the pjdfstest subset passes with the baseline
unchanged; a two-mount test (`test_two_mounts.py`): an `O_EXCL` lock file in a shared server
folder is exclusive across mounts (the second gets `EEXIST`).

### MT3

Core, new module `tests/it/group_commit.rs`:
- 200 closes within the window go out as one `write-batch`; `close` returns before it;
- `fsync` of a queued file waits for its result and returns a conflict as `ESTALE`;
- a late conflict logs a line and the next `close` on the file returns `ESTALE` once;
- a late delete conflict makes the file visible again;
- unlink of a queued pending create sends nothing; delete then re-create at one path sends the
  delete first;
- a rename drains the items below its source before the move (hold the batch with
  `hold_requests` and check the move waits);
- the committer skips an item whose InodeLock or pass is busy and sends it in the next round (no
  deadlock with a concurrent rename: run both under a timeout);
- `rmdir` after `rm` of every file in a freshly listed folder sends no request;
- a lost batch response is retried with the same key and items, and a replayed older item is
  queued again;
- the queue bounds: past `group_commit_max_queued_items`, `close` commits at once;
- `shutdown` drains the queue within the deadline and reports unsent items;
- `fsyncdir` drains a subtree.

Server: `S2`/`S3` own their endpoint tests; the mount relies on them.

e2e: `rm -rf` of 1,000 files sends `delete-batch` requests only; `fsync` after a remote conflict
returns `ESTALE`; toxiproxy (`test_failures.py`): a server stopped during a round is retried
and the files land once it is back; `fsx` and pjdfstest baselines unchanged.

### MT4

Server, `crates/agent-fs-server/tests/it/`: a new `symlinks.rs` (create, limits, taken path,
idempotent retry, delete with `If-Match`, move and overwrite, folder move keeps the text,
`GET` refused with `is_a_symlink`, a symlink in a middle segment obstructs, `links` refuse it);
`isolation.rs` and `concealment.rs` (another tenant cannot see it; a hidden folder hides its
symlinks); `audit.rs` (create, delete and move rows); `search.rs` (grep and glob skip it);
`batch.rs` (`read-batch` prefix with and without `include_links_and_anchors`); `schema.rs`
(the checks); `tests/openapi.rs` (new route, kind, field, code).

Core, new module `tests/it/symlinks.rs`: create and `readlink`; `getattr` size equals the
text length; inside texts verbatim; leaving texts rewritten for another principal's symlink and
verbatim for own under `"own"`; `"none"` and `"all"`; `symlink` over a taken name is `EEXIST`;
unlink and rename of a symlink. `attr.rs` unit tests for the inside rule (`../x` at depth 1,
`../../x` at depth 1, `a/../../x`, absolute).

e2e, `test_behaviour.py`: `ln -s`, `readlink`, `ls -l`, a relative symlink resolves inside the
mount, plain `npm ci` with bin links succeeds and `npx` runs a package binary; a symlink to
`/etc/hostname` created by another principal (through the API with a second token) dangles.
pjdfstest: add `symlink` to `PJDFSTEST_DIRS`; remove the 87 `symlink creation` lines that now
pass and re-baseline any that still fail under the header's reasons (a new reason only if none
fits, with its explanation in the header).

### MT5

`names.rs` unit tests for the new defaults. e2e: `test_dependency_folders_are_rejected` becomes
`npm install` succeeding into the mount and `__pycache__` and swap files still refused. The gate
run is `B1`'s npm scenarios on the production-like profile, numbers in the PR.

## Rollout and compatibility

- Order: `MT1`, `MT4` in parallel after `B1`; `MT2` after `MT1`; `MT3` after `S2`, `S3` and
  `MT2`; `MT5` last, behind its gate.
- `MT1`–`MT3` change kernel-visible behaviour only within the stated bounds: lookups in own
  folders up to `metadata_freshness` late, close-time errors becoming late failures, crash
  loss of queued saves. `group_commit_window_ms = 0` and `exclusive_create_claim = "always"`
  restore today's behaviour.
- `MT4` adds a node kind to the wire. Older CLIs and mounts fail to decode a listing that holds a
  symlink (`NodeKind` has no fallback); the server, CLI and mount are released together (`P1`),
  and the README notes it. The migration only adds a column and widens checks; existing rows
  are untouched.
- `MT5` changes a default; deployments that relied on the rejection keep it with
  `rejected_names`.
- The mount spec and README change in the PR of each item, as listed under each item.

## Open questions

1. **`.git` in `MT5`.** `G1` includes `git clone` through the mount, which needs `.git` allowed.
   Git also uses `O_EXCL` lock files (`index.lock`) in folders it creates, which `MT2` would
   defer. Recommended: allow `.git` in `MT5` only if `B1`'s `git clone` meets 5× local, and keep
   `.git/` lock files correct by treating `*.lock` names as claim-always (a one-line exception
   in `MT2`'s rule).
2. **Own-folder knowledge beyond own folders.** `npm install` after a bump writes into existing
   server folders too. Recommended: not in v0.1; measure the remaining `stat`s with `B1` after
   `MT1`–`MT3` and extend renew-by-listing to recently listed folders only if the targets miss.
3. **Rename of a queued, never-uploaded file** could retarget the queued upload instead of
   upload-then-move (one request instead of two for temp-file saves). Recommended: later; it
   changes how a replacement appears in history (a write of the target instead of a move).

## Roadmap corrections

- `MT2` depends on `MT1` (the own-folder rule), not only on `B1`.
- The `rm -rf` target (10× local, 3.0 s) needs 10,145 deletes in about 3 s. At `S2`'s target
  (0.5 s per 1,000, bound by per-row triggers, report sections 3 and 4) that is about 5 s
  serially; two rounds in flight on 2 vCPU may approach 3 s but no measurement supports it.
  Either `S2` must beat its target, or the target needs `F1`-style deletes, or it should be
  relaxed for v0.1.
- `G1`'s `git clone` through the mount needs `.git` out of the rejected names, which no item
  owns; `MT5` is the natural owner (open question 1).
- `MT1`'s "prime attributes from listings" is already done (`READDIRPLUS` and `push_listed`);
  the item's remaining work is own folders and folder times.
