# mindmount Mount — Design (spec 3)

**Date:** 2026-10-24
**Branch:** `worktree-mindmount` (from `main`)
**Status:** Draft — awaiting review
**Builds on:** `docs/specs/2026-10-23-mindmount-server-design.md` (server v1,
implemented). Integrating a specific platform (sandbox pod, token issuing) is a later,
separate project.

## Problem

Agents and the programs they run (`ls`, `cat`, `grep -r`, `find`, editors, Python,
pandas, openpyxl) work on files through the file system, not through an HTTP API.
mindmount stores files behind its API only. A mount makes mindmount files appear as a
normal folder, so any program can use them, while the server keeps enforcing
permissions, history and concurrency.

The mount must feel smooth: listing, reading and saving should cost about what a direct
API call costs, and never hang a whole sandbox because one request is slow.

## Evidence

A throwaway spike (2026-10-24) mounted the real server with `fuser` inside Docker and
measured five caching modes. Key numbers (single runs, M4 Pro, Docker Desktop):

| Operation | No caching (TTL 0) | 1 s TTLs + ETag content cache |
|---|---|---|
| `ls -l`, 20,000 files | 93 s, 100k requests | 0.6 s, 21 requests (= raw API) |
| `grep -r`, 5,120 files | 28 s | 7 s cold, 1.5 s warm (no content re-transfer; the spike sent list calls only) |
| `find`, 585 folders | 5.1 s | 1.5 s (one list call per folder) |
| Editor-style save | — | 5 requests |
| 50 MB read | — | ~200 MB/s cold; warm from page cache, 0 requests |

Server round trip: stat 0.8 ms, small `GET` 0.95 ms, list page of 1,000 23.6 ms.
Server-side `grep` over the same tree: 0.09 s, 1 request.

Findings that shaped this design:

- TTL 0 is unusable; 1 s TTLs with `READDIRPLUS` make `ls -l` as fast as the API.
- ETags validate cached content, so a repeat `grep -r` re-transfers no content. With
  subtree reads (below), it sends metadata-only subtree pages.
- Fetching new content while the kernel kept the old size produced a **torn read**;
  invalidating the inode when the ETag changes prevents it.
- Answering "not found" from a cached listing hid a file created by another mount.
- A single-threaded request loop stalled every process for 20 s when the server hung.
- A sidecar's mount can be shared with an unprivileged container through mount
  propagation. A dead sidecar shows an empty folder; a stopped one leaks its mount.

TigerFS (timescale/tigerfs, reviewed as reference) avoids none of the network-mount
costs and loses correctness in several places: capped unordered listings, no content
cache, last-writer-wins, appends and partial writes that lose data, new files invisible
until close, every error as `EIO`, no client timeout. This design avoids each.

## Goals

- `mindmount mount`: a Linux FUSE mount of one server subtree, as one token sees it.
- Behaves like a local folder for common tools: shell redirection and append, partial
  overwrite, `mkstemp` + rename, editor saves, `truncate`, `head`/`tail`, large files.
- Smooth: 1 s metadata freshness, kernel page cache validated by ETag, no request
  blocks another, ranged reads for large files.
- Safe: a save never silently overwrites a change this mount did not see; the server
  stays the only authority for permissions.
- Clear failures: precise error numbers, a readable error log inside the mount, a
  status file for health checks, bounded timeouts.
- Runs as a sidecar: the agent's container needs no token and no privileges.

## Non-goals

- Windows mounts. The FUSE mount is Linux-only; macOS has the NFS backend (below); the core library builds everywhere.
- A local storage layer. Dependency folders and editor scratch files are rejected, not
  stored locally (may be revisited after real use).
- Conflict copies or merging. A losing save is rejected.
- Modes other than "executable", owners, hard links, symlink creation, extended attributes,
  special files.
- The sandbox pod spec, token issuing and rotation. The mount reads a token file; who
  writes it is the integration's job.
- Offline operation. Saves wait in a short in-memory queue (see "When uploads happen"); it is
  not a store: it does not survive a restart and holds nothing the mount cannot send.

## NFS backend

`mindmount mount --backend nfs` (the default on macOS) serves the same core through an
in-process NFSv3 server on `127.0.0.1`, mounted with `mount_nfs` (macOS) or `mount -t nfs`
(Linux). NFS has no open or close, so a file is saved after an idle time instead of at
`close`, and macOS's own files (`.DS_Store`, `._*`) stay local. The design is
`docs/specs/2026-11-19-macos-mount.md`; the user page is `docs/guide/macos.md`.

## Architecture

```
apps/mindmount/crates/
├── mindmount-client/   # + conditional writes, ranges, delta writes, timeouts, retries, token file
├── mindmount-mount/    # NEW
│   ├── core/          # all behaviour; async (tokio); no fuser types; builds on macOS
│   ├── adapter/       # fuser::Filesystem → core; Linux only
│   └── status/        # virtual /.mindmount/ folder
└── mindmount-cli/      # `mindmount mount` (FUSE on Linux, NFS on Linux and macOS)
```

- **`core`** owns the inode table, metadata and content caches, write buffers, base-ETag
  rules, local empty folders, rejected-name patterns and the error mapping. Its API
  mirrors the FUSE operations in plain Rust types (inode numbers and names in;
  attributes, data or an `Errno` out).
- **`adapter`** implements `fuser::Filesystem`. Each request is moved onto a tokio task
  that calls `core` and replies from that task (`fuser` reply objects are `Send`), so a
  slow request never blocks another. Mount options: `READDIRPLUS` (always),
  `ATOMIC_O_TRUNC`, `auto_unmount`, `default_permissions`, `allow_other`.
- **`status`** serves the read-only virtual folder `/.mindmount/` (see "Status folder").

### Command

```
mindmount mount <mountpoint> --server URL [--root /path] [--read-only]
               [--token-file F] [--uid N --gid N] [--config F] [-q|--quiet]
```

`--quiet` (`MINDMOUNT_QUIET`, or `quiet = true` in `--config`) hides the mount's start, stop and
save-report lines.

- `--uid`/`--gid`: the owner shown for every entry; set to the workload's user (see
  "Permissions and modes").

- `--root` (default `/`): the server path shown at the mount point. Several subtrees
  mean several mounts.
- `--read-only`: every write returns `EROFS` locally, with no request.
- `--token-file`: re-read when the file changes, and after a `401` (then the request is
  retried once). It is the CLI's global option and conflicts with `--token` /
  `MINDMOUNT_TOKEN` (accepted for tests); auth mode `none` works for dev.
- Runs in the foreground. On a signal it first lazily detaches the mount (new opens
  stop; open files still save on close), then sends the queue (batch after batch) and
  uploads every other dirty buffer at once within a deadline (default 20 s; entries it could
  not send, and files whose batch was refused, are counted as unsaved) and logs any it could not save (an unlinked file's buffer is
  not a save), then waits a bounded time (5 s) for the FUSE session to end. If processes
  still hold the mount, it saves (or logs as not saved) the writes they made since, within
  at most 2 s (less when the earlier steps used the budget), and exits regardless. A second
  signal during the shutdown forces exit at once: the mount logs how many buffers were not
  saved and exits with status 1. A batch still in flight when the flush deadline passes is
  reported as unsaved, yet the server may still apply it after the report. The whole shutdown takes at most the flush deadline plus 5 s,
  so the container's stop grace period must be longer than that. An external unmount has
  already closed every file, so nothing is left to save: written data its own close did not
  save was discarded and logged at release. On start it lazily unmounts a stale mount at the same mount point.

### Configuration (defaults)

| Setting | Default |
|---|---|
| Attribute / entry TTL given to the kernel | 1 s (never 0) |
| Negative (not found) TTL | 1 s, after a real `404`, and inside a folder this mount just made (see "Metadata") |
| Metadata record freshness | 1 s |
| Content cache | disk LRU, 1 GiB, in the mount's own folder (see below) |
| Whole-file fetch threshold | 8 MiB (larger files use ranges) |
| Range (the cache unit of a large file) | 1 MiB of a 4 MiB chunk (a constant) |
| Read-ahead (`read_ahead_ranges`) | 4 ranges ahead of a sequential reader |
| Manifests kept | 256 versions, least recently used dropped first |
| Metadata request timeout | 10 s |
| Transfer timeouts | downloads: 10 s without progress; uploads: deadline from size and a minimum rate |
| Retries | 3 attempts, 100 ms / 400 ms / 1.6 s, each cut to a random 50-100 % (jitter) |
| Requests in flight | 64 |
| Shutdown flush deadline | 20 s |
| Group commit window (`group_commit_window_ms`) | 10 ms; 0 sends as soon as no batch is in flight |
| Immediate-claim names (`immediate_claim_names`) | `["*.lock"]` (see "Creating") |
| Rejected names | see "Rejected names" |
| Change feed | always on, no setting (see "Change feed"); a server that refuses feeds leaves every answer on the 1 s freshness |
| Folders subscribed | at most the server's `max_folders` (2,000), each until 20 s (`idle_secs`) after its last use |
| Feed reconnect | none after the connection's age limit; a random 0–1 s after a drain or a lost connection; 1 s doubling to 30 s while attempts fail; after a silent connection (10 s with nothing heard, or a frame or ping not sent within 10 s; pings every 5 s), a 1011 close or a 1008 close (token expired) the backoff keeps doubling instead of starting over, plus the random 0–1 s |

**The mount's own folder.** `--cache-dir` (default `/var/cache/mindmount`) is a parent
folder that several mounts may share. Each mount creates its own `mount-<random>/`
folder there, mode 0700 (it holds cached tenant content), with a marker file it holds an exclusive lock on for its lifetime, and
keeps its content cache and write buffers only inside it. At start it removes sibling
folders only when they carry the marker and their lock is free (left by a crashed
mount); it never removes anything else, and never the parent itself. On a clean exit it
removes its own folder.

## Read path and caching

### Metadata

- When this mount changes a path, the records of the folders above it are kept for `getattr`
  only, while their request is less than 1 s old: `rm -r` sends at most one `stat` per folder
  per second. Every other use sees no record, so a folder that may have vanished is still asked
  about.
- The kernel caches attributes and names for 1 s. `READDIRPLUS` returns attributes
  with each listed name, so `ls -l` costs one list call per 1,000 entries.
- "Not found" is cached by the kernel for 1 s only after a real `404`, a local answer in a
  new folder (next point), or a folder prefetch's answer, for the time it has left (see
  "Folder prefetch"). Timeouts and transport errors return an error and are never cached as
  absence. The mount keeps a stat's `404` as an absence for `metadata_freshness` (1 s) from
  its request, so the checks right after a lookup (`mkdir`'s free-name check, `rename`'s
  target) send no second `stat`. A lookup answered from a kept absence is cached by the
  kernel only for the time the absence has left (at most `negative_ttl`). A found entry stored
  for a path drops the older absences of the folders above it; this mount's own changes drop
  absences as they drop records.
- **New folders answer "not found" themselves.** `mkdir` notes the folder's creation time.
  For `negative_ttl` from then, a lookup of a name inside it that the mount does not know
  answers not found without a request, cached by the kernel only for the rest of that time;
  so does the "name is free" `stat` of a `mkdir` inside it. "Knows" means any inode in the
  mount's table at that path, whatever its origin (a file saved here or moved in by a rename
  included), or a queue entry. A folder made inside such a folder gets its own note. The note
  belongs to the folder's inode, so a rename of the folder carries it. It ends when the time
  is up, or when a listing of the folder is fetched from the server (an `opendir`): from then
  the server's answer counts. A file another machine writes inside shows within about 1 s.
- Every stat, list and subtree-read result fills a per-inode **metadata record**: kind,
  size, mtime, ETag, version, `can_write`, node id, link target. Records are fresh for
  1 s, counted from when their request was sent, and longer while the change feed keeps
  their folder (see "Change feed"). Records whose request was sent more than 120 s ago (or
  the freshness window, if longer) are dropped from memory, whether used since or not; the
  mount root's never is, nor is a record in a subscribed folder. Those are bounded by the
  folders: at most `max_folders` (2,000) are subscribed, each until `idle_secs` (20 s) after
  its last use; the records in one folder are not bounded.
- **Newest answer wins.** An answer is dropped when the record already held was asked for
  later, or when this mount changed the path (a save, create, unlink or rename, or a
  rename of a folder above it) after the request was sent. Otherwise a listing generated
  before this mount's own save could roll the record back, serve the old version and
  make the next save a false `ESTALE`. A `stat` outdated this way is sent once more.
- **Times of a pending change.** While a change waits for its save, `stat` shows the
  local change's time as `mtime` and `ctime`. After this mount's own save, that version
  keeps the local time. An exclusive create of a name not on the immediate-claim list is a
  plain create until its save, so it shows its local times too; one on the list replies with
  the server record's times. A rename of the file ends the kept time: the server's
  `modified_at` of the move shows. Other
  mounts, and this mount after a restart, show the server's `modified_at` for the same
  version, so `mtime` can differ across mounts and moves once on remount.
- **Times of a folder.** A folder shows as `mtime` and `ctime` the time of this mount's last
  create, unlink, rename or `mkdir` in it, or of its own `mkdir` (kept on its inode), when
  that is later than the server's `modified_at`; an implicit folder has none (time 0). A
  folder can turn from local to the server's while its first file's save is queued, and
  the batch landing changes nothing in it, so its time does not move then.
- An unlinked or replaced file that is still open answers `getattr` from its inode (the
  last attributes reported, with its buffer's size), never by its old path.
- **Inode numbers are never reused.** A path that changes kind (a file replaced by a folder
  on another client, or the reverse) gets a new number; the old inode is an orphan for its
  open handles, and a folder's children are orphaned with it. The kernel treats a number
  that comes back with another type as corruption and fails every handle on it with `EIO`.
  The mount root keeps its number. A local folder or a file not uploaded yet keeps its
  number and kind whatever a listing reports at its path (local entries win, as in
  `lookup`): its unsaved data stays, and the conflict surfaces when it is saved. A server
  folder that the server now reports as a file while a file not uploaded yet lies below
  it is kept as a local folder, with the folders down to that file, so the file stays
  readable by name: copy it elsewhere (`cp`) and close it to save its contents (a rename
  first uploads it, which the server refuses). Once no such file is left below (closed,
  saved or removed), the folder is the server's again and the next lookup shows the
  server's file under a new number.
- **Folder prefetch.** The second lookup miss in one folder within `metadata_freshness` (1 s)
  of the first lists the folder once. A miss is a lookup that would send a `stat`: no fresh
  record and no local answer (the status folder, a local entry, a new-folder note). The first
  miss stats as before, except in a folder this mount made, where the first miss lists at
  once. The listing is one `list` page (at most 1,000 names), stored as an
  `opendir` listing is (records, hides, own changes, local kinds win); lookups that miss in
  that folder while it is in flight wait for it instead of sending their own `stat`.
  - For 1 s from when the listing request was sent, a name in it answers from its record (so
    `lookup`, `getattr` and `unlink` need no `stat`), and a name not in it answers not found,
    cached by the kernel only for the time left (at most `negative_ttl`). The listing covers
    every name when it has no next page; with a next page, the names up to the last one listed
    in byte order (the server sorts names bytewise). A name past that range stats, without
    listing again while the page is fresh.
  - A listing from an `opendir` (every page) or a fresh recursive-read snapshot answers the
    same way for the same time, for every name of the folder.
  - This mount's own changes win (see "Newest answer wins"): a name is never answered "not
    found" from a listing while this mount has an inode at that path, a queue entry at or below
    it, or changed the path after the listing request was sent. A folder this mount emptied and
    keeps is still found.
  - A listing that answers `404` (first page) means the caller can see nothing at or below the
    folder, so it answers every name in it not found for the same 1 s, like a listing with no
    names. `mkdir`'s free-name check uses these answers too: a name a recent listing does not
    have is free, with no `stat`.
  - A listing that fails never means "not found", and the folder's misses count from zero.
    One that gets no HTTP answer (a timeout or a transport error) fails the lookup, and every
    lookup waiting on it, with the error a stat would get, without a stat: against a hung
    server a stat would only wait for the same timeout again. After any other error
    status the lookups stat. A rename of the folder or its `rmdir` forgets its listing.
- Each `opendir` re-lists the folder, so new and deleted files from other mounts appear
  at once, except in a folder the change feed confirmed: there `readdir` answers from the
  kept listing (see "Change feed").

### Change feed

The mount keeps one websocket to the server, `GET /v1/feed` (spec
`2026-11-16-change-feed.md`). Over it the mount names the folders whose answers it holds
(**folder subscriptions**), and the server sends a line for each change in them, plus a
**feed cursor** about every 250 ms. No setting turns it off; a server that refuses feeds
(`503`) leaves every answer on the 1 s freshness, on the same code path.

- **Subscribing.** A lookup, `stat`, open, read or write uses the folder that holds the path;
  a listing uses the folder itself; a path walk uses every folder on it; a recursive read
  uses every folder it found. A folder's first use subscribes it, and records the cursor the
  mount holds then (its trust cursor). Subscribes go out batched, at most every 250 ms, each
  batch carrying the oldest trust cursor in it; the server catches the folders up from there
  and confirms them. It confirms only folders the token's stat shows: a missing folder and
  one the token cannot read are both refused `not_visible`. Such a folder stays on the 1 s
  rule and is subscribed again at a use at least 1 s after the refusal
  (`NOT_VISIBLE_RETRY`): a folder this mount created reaches the server only when something
  in it is saved, and must not stay untrusted after that. A subscription ends 20 s after the
  folder's last use, or least recently used first past 2,000 folders, with an
  `unsubscribe`.
- **One trust check** decides for records, absences, kept listings and recursive reads. An
  answer is valid when its request was sent less than `metadata_freshness` ago; or when it is
  not a link's entry, its request was sent after the mount received the folder's trust
  cursor, no line covering the path arrived while it was in flight, and the folder is
  confirmed on a connection whose last cursor's snapshot is less than `metadata_freshness`
  old. The snapshot is taken as the cursor's arrival (when the first frame of its check was
  read, before the mount handled it) − its `age_ms` (counted by the server up to the write,
  its send queue included) − the longest time it may have spent on the network: the largest
  round trip of the connection's last 4 pings (the connect round trip before the first pong),
  or how long the oldest unanswered ping has been out, if longer. So neither a slow check, a
  server queue nor a slow network stretches trust. While
  the cursor keeps arriving, a subscribed folder answers lookups, `stat`s, "not found" and
  listings with no request. A link's entry stays on the 1 s rule: a change of its
  target writes nothing at the link's path. Folders at or below a link are refused by the
  server and stay on the 1 s rule too.
- **Requests in flight.** Each `stat`, listing (counted from its first page) and recursive
  read is registered while in flight. A line for its path, for a name in the listed folder,
  or a `gone`, `relist` or `ended` for a folder above, marks it raced: its answer is stored
  but stays valid for 1 s only.
- **A line never replaces newer state.** A line that matches what the mount holds (same
  node, version, kind and size; a `gone` where an absence or a listing without the name is
  held) is ignored: this covers the mount's own saves. An `entry` for the held node at a
  lower or equal version is ignored. A newer version of the held node, or a line for a path
  the mount holds nothing about, is applied. Any other line (another node, a `gone` where an
  entry is held, an `entry` where an absence or a listing without the name is held) drops
  the record and the name's place in the folder's listing: the next use asks the server. A
  line for a path this mount changed within the last 120 s and holds no record of only drops,
  so a line built before an own delete never brings the file back.
- **What each line does.**
  - `entry`: the record is replaced (as of the line's arrival), the folder's kept listing
    names it, and the recursive read stops answering for the folder.
  - `gone`: the path is kept as absent, its name leaves the folder's listing, and every
    record, listing and recursive read below it goes.
  - `relist` (more than 100 lines for the folder in one check, an access change at or below
    it, or a change at the folder's own path): every answer in the folder sent before the
    line falls back to the 1 s rule, its listing goes, and the next lookup miss there lists
    the folder at once; that listing answers for every name again.
  - `ended`: everything cached at and below the folder goes. The server sends it for every
    access change or link change at or above the folder, and when the token's stat no
    longer shows a folder it holds. After `link` the folder is not subscribed again until
    its use starts afresh (after it went idle), and an answer to a subscribe still in flight
    does not confirm it; after `access_changed` its next use subscribes it again.
  - A line for a folder the mount no longer subscribes is ignored.
  A file's content is not touched: the content cache is keyed by version (a large file's by
  chunk id), so the next open fetches the new version, and only the ranges it does not hold.
- **Kernel.** For a line that changes what the mount holds, the feed task drops the kernel's
  name (`inval_entry` on the parent's inode) and the inode's attributes (`inval_inode`), when
  the mount has those inodes. It holds no mount lock and runs the calls on a blocking thread:
  the kernel takes the folder's lock for `inval_entry`. The kernel's own timeouts stay 1 s.
- **Listings.** A complete listing of a confirmed folder is kept while the folder is
  subscribed and is updated by lines; `readdir` answers from it with no request while every
  name in it has a valid record. A name a line left unknown, a `relist`, or an entry this
  mount saved, created or moved into the folder after the listing was sent (its line matches
  the record the change left, so no line adds it), makes the next `opendir` list the folder
  again.
- **Losing the feed.** Nothing is cleaned up: trust ends 1 s after the last cursor's
  snapshot, and every answer falls back to the 1 s rule. A "not found" the feed keeps valid
  goes to the kernel only for the trust it has left, so no negative entry outlives it; a
  found entry still gets the whole `attr_ttl`, as without the feed. A connection that ends
  (a drain, a full queue, a lost socket) is opened again: at once after the age limit
  (`going_away {age}`), after a random 0–1 s otherwise, then with backoff from 1 s to 30 s
  while attempts fail. The mount pings the server every 5 s; an instance with no subscription
  sends no cursor, and its pong keeps an idle connection alive. A connection from which
  nothing arrives for 10 s (two missed pongs, and 40 times the 250 ms cursor interval) is
  given up, and so is one that cannot take a frame or a ping within 10 s: a cut with no
  close ends there (a socket error is a lost connection). A silent end does not start the
  backoff over: the mount waits the current backoff (1 s the first time) plus a random
  0–1 s, and doubles the backoff, up to 30 s, so a path that keeps going silent is retried
  less and less often. A close with 1011 (the server failed to build this token's lines three
  checks in a row, or could not read a subscribe's cursor) and a close with 1008 (the token
  expired; the server then refuses it with `401` until the mount has a new one) back off the
  same way, so such a token reconnects at most about every 30 s. The mount sends its set again: folders confirmed on the old connection
  from its last cursor, the others from their oldest trust cursor. They stay trusted through
  the old connection's last cursor until the new one confirms them. On `start_over` (the
  server lost its place: a catch-up too long, a cursor it cannot use, a failed group, a check
  over its row limit, or repeated failed checks) every trust cursor becomes the new cursor, so answers fall back to
  the 1 s rule, and every folder is subscribed again after a random 0–1 s; a folder is listed
  again only when it is used. A message the
  mount cannot read closes the feed with 1002 and reconnects.

### Content

- **Content cache:** a disk LRU keyed by `(node_id, version)` for a file up to 8 MiB, and by
  `(chunk id, range index)` for a larger one (see "Large files"). Content for a key never
  changes, so a hit needs no check.
- **Small files** (≤ 8 MiB) are fetched whole on open:
  - If a fresh metadata record's ETag matches the cached copy, open sends **no request**
    and sets `FOPEN_KEEP_CACHE`, so the kernel page cache is reused.
  - Otherwise open first refreshes the metadata (`stat`). An unchanged ETag serves the
    cached copy with no content request. A file now larger than 8 MiB switches to ranged
    reads. A changed, small file is fetched whole, which stores the new copy and
    invalidates the kernel's cached pages and size for that inode
    (`notify_inval_inode`), so a reader never sees new bytes cut to an old size. (A
    conditional `GET` before the size check could download a grown file whole into
    memory.)
  - The whole `GET` carries `If-Match` with the record's ETag (none when the record has
    none), so it never returns a version the size check did not see. A file that changed
    since its record (even a fresh one: another writer can save between `stat` and `GET`)
    answers `412`: the record and the kernel's cached size are dropped, and the open
    re-stats once and decides again, so a file now large switches to ranged reads. A
    second `412` fails the open with `ESTALE`, logged.
- **Large files** (> 8 MiB) fetch nothing on open, not even the manifest. The first read
  (or hole read) of a version fetches its manifest (`GET ?manifest` with `If-Match`), once:
  concurrent reads join it, and the mount keeps the manifests of the files it read and of
  its last saves in a bounded map (256). The cache unit is a 1 MiB range of a 4 MiB chunk,
  keyed `(chunk id, range index)`; a miss is a ranged `GET` of the file, pinned with
  `If-Match`, inside one chunk (the file's last range may be short). Chunk ids are never
  reused, so a range another mount's save did not change is never fetched again: after a
  4 KiB write to one chunk elsewhere, a re-read fetches the new manifest and that chunk's
  four ranges. A manifest whose `chunk_bytes` is not 4 MiB fails the read with `EIO` and one
  line in `/.mindmount/errors` (mount and server ship together: no second read path). A file
  stored inline on the server (a manifest with no chunks) is read as one piece, cached whole
  by version. A sequential reader keeps `read_ahead_ranges` (4) ranges fetched ahead of it.
  Each range is fetched once: concurrent reads of it join one request, and it gets at most
  one read-ahead. A kernel read of a cached range reads only the bytes it asks for, and a
  downloaded range is written to the cache off the reader's path. A failed read-ahead is not
  logged; a read that fails is. `head` and `tail` on a 50 MB file read about 1 MiB.
  - **Own saves keep the cache warm.** A save of a file over 8 MiB asks for the new
    version's manifest (`?manifest` on the `PUT` or `PATCH`), which is added to the map
    under the new version's key; the old version's manifest ages out of the map as the least
    recently used. Off the reply path (two saves at a time), the mount caches every range of
    the new version it fully holds: written bytes, plus base bytes it holds in the cache for
    the buffer's holes. A range it does not fully hold is not cached, and neither is a range
    already cached (a range of an unchanged chunk has the same chunk id; a read may have
    cached one meanwhile). One save warms at most a quarter of the cache's capacity (256 MiB
    of the 1 GiB default), in file order, then stops: local disk is cheaper than another
    download, a file up to that size stays fully warm, and one save cannot flush the cache.
  - **The kernel's copy.** The version served is recorded apart from the cache key (a range
    key names no version), so a version change still drops the kernel's attributes and pages.
  - **Pinned to a version.** The handle records the ETag it was opened at, and the manifest
    request and every ranged `GET` send `If-Match` with it, so ranges from different versions
    never mix.
    If another writer saved a new version meanwhile, the server returns `412` (to the
    manifest request or to a range): the read returns `ESTALE` (seen as `EIO` through the page cache, see "Known limitations") and
    a line goes to `/.mindmount/errors`. Re-opening reads the new
    version. Old versions are not kept readable for open handles.
  - **A file open for writing on this mount** is read through its partial buffer by every
    handle opened while it is being written (see "Writing", "Hole reads"): written bytes come
    from the buffer, holes are fetched as the same version-pinned ranges, pinned to the
    buffer's base. Since those handles share that base, a save by one never makes another's
    reads `ESTALE`; a save by another writer does (a replaced version is not kept readable). A
    read-only handle opened before the write state existed keeps reading ranges pinned to its
    own version (see "Known limitations").
- Content in Postgres (≤ 256 KB by default, text or binary) is always under the
  threshold, so it is fetched whole in one request. A file over the threshold is a
  manifest of chunks on the server, which serves each range from the chunks it covers.

### Recursive reads

When the access pattern looks recursive (several `opendir` calls under one subtree
within a short window), the mount reads that subtree with the resumable `read-batch`
prefix mode (see "Server and client changes"): metadata for everything below, plus
inline content for small text files. `find` and the first `grep -r` then cost a few
calls instead of one per folder and one per file. Every `opendir` of a server folder counts,
also one that a kept listing answers (a folder the change feed confirmed). Such an opendir
starts the read only when this mount added something under a listed folder at or below the
walk's root since that listing: a walk whose upper folders answer from kept listings and whose
lower ones do not (this mount saved into them, say a `git checkout` before `rm -r`) is still
one walk, read in one go, and a walk over an unchanged kept tree sends no request. A plain `ls`
never prefetches. The read is
not started while this mount has a delete queued or in flight at or below its root: a delete
walk (`rm -r`) never reads the content, and the walk lists folder by folder instead. A read
that is running goes on.
A later read of the same subtree (or a folder inside it) leaves content out
(metadata-only pages) while the content cache has evicted nothing since the read with
content: unchanged files open from the cache, changed ones are fetched at open.
Changes this mount makes while a subtree read is in flight are applied to it before it
is used: the folders they touch are listed again, the rest of the read stays usable.

### Freshness across mounts

- New and deleted names: **within about 1 s** for a lookup (`stat`, `open`, `test -e`). In a
  subscribed folder, the change feed's line (about every 250 ms) drops or updates what the
  mount holds, and the kernel's name for it. Without the feed, a mount that listed a folder
  recently (a folder prefetch, or a subtree read) answers from that listing for up to 1 s,
  so a name another mount or an API client creates there can stay "not found", and a
  deleted one found, for that long. A listing (`ls`, each `opendir`) re-lists the folder
  and shows them at once, except inside a subtree being read recursively, where the
  snapshot's names may be up to 1 s old, and in a folder the feed confirmed, whose kept
  listing the lines keep up to date.
- An access change (a grant, a revoke, an anchor added or removed) ends the subscriptions at
  or below it and relists the folders above, so a file that becomes readable shows within
  about 1 s too.
- Changed content and attributes: within about 1 s. A reader sees either the old or the
  new version, never a mix.
- **Within one mount, a reader sees unsaved writes.** While a file has a write buffer in
  this mount (a new file not uploaded yet, or a file open for writing), every open of it
  — including a read-only open from another descriptor — reads that buffer, not the
  server's older copy (or a `404` for a new file).

## Write path and conflicts

### Creating

- **Plain create** (`>` redirection, `open(…, "w")`, editors): the file exists in this
  mount at once (`stat`, `fchmod` work locally) and is created on the server by its
  first upload, with `If-None-Match: *`.
- **Exclusive create** (`O_EXCL`, used by lock files and `mkstemp`). The kernel looks the
  name up first, so a name that exists on the server is refused at once with `EEXIST`.
  - A name on `immediate_claim_names` (globs on the file name, like `rejected_names`;
    default `["*.lock"]`) sends an empty `PUT` with `If-None-Match: *` at once, because
    exclusivity across mounts needs the server. A `412` returns `EEXIST`. Its content follows
    through the queue. Two `git commit`s racing on `.git/index.lock` from two machines: one
    gets `EEXIST`.
  - Any other name is created locally, as a plain create is, and marked "must not exist". Its
    first save goes in a batch with `if_none_match: "*"`. A name created elsewhere between the
    lookup and the save fails late: the buffer is lost (`ESTALE` on the next `fsync`, or on
    `close` of a handle opened before the failure) and the errors file gets a `create` line.
- Rejected names return `EPERM`; a read-only mount returns `EROFS`. Both locally.

### Writing

- Each file being written has one **buffer**, a **partial buffer**: a sparse temp file in the
  sidecar's storage, shared by every handle on that file in this mount, with the version the
  next save replaces (its base), the file's length, the byte ranges held locally (written, or
  read from the base) and the ranges written since the base. Design:
  `docs/specs/2026-11-15-large-file-writes.md`.
- **Opening for writing downloads nothing**: one metadata lookup, with or without `O_TRUNC`.
  With `O_TRUNC` the buffer starts empty and keeps its base, for `If-Match` and as the source
  of a delta. A cut followed by growth reads zeros, not base bytes.
- **Hole reads.** A hole is a range of the base that is neither held nor written. A read of a
  hole (through any handle that reads the buffer, a read-only one included) fetches it first:
  from the content cache when it holds the base version whole, else through the base's
  manifest (fetched at the first hole read; opening for writing still fetches nothing) as
  1 MiB ranges by chunk id, version-pinned (which also fill the content cache), written straight into the temp file, and only where
  nothing is held, so a write is never overwritten by base bytes and a small edit of a
  multi-gigabyte file uses bounded memory. A `412` (another writer replaced the base) is
  `ESTALE` and loses the buffer, as a lost save does. Handles on the same mount opened while
  the file is being written share the buffer, so a save by one of them moves the base for all, and their later hole reads are
  pinned to the saved version, never `ESTALE`. A hole read on a file whose last save's answer
  was lost settles that save first (see "A pending upload keeps its key across flushes").
- **One file, one sequence of changes.** Each file has a per-mount lock held while its
  buffer is set up or dropped, while a direct save of it uploads, while the group commit
  sender copies its buffer and while it applies the result (not during the send), and during
  a `rename`, `unlink` or `truncate` of it (a folder rename also waits for the files being
  written below it). So two concurrent opens share one buffer, a save never goes to a name
  that a rename is changing (a queued save cannot change path in between, because of the
  rename rule in "Lock order"), and an `unlink` racing a new file's first save deletes the
  saved file rather than leaving it behind. Reads and writes into the buffer do not take
  this lock.
- **Lock order.** A rename registers its source as an in-flight root, waits for the batch in
  flight, sends the queue and waits for its answer (holding only the root), and only then
  computes its lock set, waits for the direct saves and creates already running below it,
  and takes InodeLocks. While the root is registered no entry at or below it can join the
  queue. A save, create or `unlink` takes a path pass (it waits while a root is at or above
  its path) before its InodeLock. Nothing waits for a root, a pass or the sender while
  holding an InodeLock or a pass; a flush that finds the queue full lets go of both, waits
  for room, and starts again. A rename's own saves take no pass. Nothing takes a pass or
  starts a rename while holding a pass: a nested pass would wait for a root that waits for
  the outer one. The sender holds a file's InodeLock only to copy and to apply, never across
  the send, and takes no pass and never waits for a root. A file the batch cannot carry
  (over the known inline limit, a pending replay) is saved directly in its own task, which
  holds that file's InodeLock for its upload, as a direct save always has.
  `open_for_write` takes no pass and sends nothing but its metadata lookup. A hole read that
  must settle a lost save first lets go of the buffer, takes the path pass and then the
  InodeLock, as a save does.
- **When uploads happen:**
  - A file is **dirty** after a write, a plain create, an open with `O_TRUNC`, or a
    `truncate`.
  - `fsync` uploads a dirty file. `flush` (each `close`) uploads a file that had a
    `write`, so errors reach `close()` and `fsync()`.
  - **Delta or full.** Each save sends one of:
    - a **delta write** (`PATCH`, a librsync delta against the base) for a file whose base and
      result are both over the inline limit, when the delta is less than half the file:
      - a **range delta** for appends and writes at offsets: a copy of each unchanged range
        of the base and the bytes written, built from the buffer's ranges with nothing read.
        Holes are copied on the server, never fetched: `>>` onto a 1 GiB log sends about the
        new bytes. It carries no expected hash (`If-Match` and the codec's tests guard it);
      - a **rewrite delta** for a file cut to 0 and written again (`O_TRUNC`, as an editing
        agent saves): when the base is over the inline limit and every range of it is in the
        content cache at the cut, found through its kept manifest (none is fetched at the
        cut) (the file was read through this mount), a signature of the
        base is computed in the background, and the save diffs the new content against it
        (one pass, one hash), sending `x-mindmount-content-hash`. Without a signature (the
        file was not read here, or a range was evicted) the rewrite is a full upload: the
        mount never downloads a base to diff it. A rewrite whose delta reaches half the file
        (unrelated content) is a full upload too, after one full scan;
    - a **full upload** otherwise (a new file, an unknown base, a base or result within the
      inline limit, a delta of half the file or more): holes are fetched first, then the
      whole buffer goes with `If-Match` and `x-mindmount-content-hash`, through group commit
      within the inline limit, else as a direct `PUT`.

    A save moves the base to the answered version; what is held stays held. A `422
    content_mismatch` on a delta is a mount bug: a line in `/.mindmount/errors` names the
    base, the expected hash and the refused key, and the save fails with `EIO`: the bug shows
    instead of being hidden by a slower full upload. A delta of more than 65,536 `COPY`
    commands (`MAX_DELTA_COPIES`) is not sent: the save is a full upload, and a rewrite delta
    the server refuses with `422 delta_too_complex` is sent whole the same way, with no error
    line.
  - A file dirty only from an open with `O_TRUNC`, a plain create or a `truncate` is
    saved at its last `release`, because the shell's `>` closes a duplicate descriptor
    before the command writes. So `echo two > f` records one change on the
    server, not two. (`cat a > b` of a file on the mount is one copy request, see "Request counts".)
  - **Group commit.** A save at `flush` or `release` does not send at once. A file within the
    known inline limit (the tenant's, learned from each batch answer,
    starting at 256 KiB) with no upload of unknown outcome pending joins a **queue**, and
    `close()` of such a save returns before it, except an edit of a server version (below). The queue holds at most one entry per path. One sender
    task per mount starts a window (`group_commit_window_ms`) at the first entry; when it ends,
    or the queue holds a full batch (1,000 entries or 64 MiB of bodies), the sender sends the
    queue as one `POST /v1/batch`, one batch in flight at a time. A file the batch cannot
    carry (over the known inline limit, a pending replay) is saved directly, as before, in its
    own task. A queued file's holes are read at `flush`, before it is queued, so each `close`
    pays its own reads and the sender reads none before a batch (its own fill stays as a
    backstop that sends nothing when there are no holes). So `>>` onto a small file reads it
    (from the cache, or one ranged read) and saves it whole in a batch.
  - An `unlink` of a server file queues a `delete` (with today's `If-Match` base) instead of
    sending one, hides the name (see "The queue in the mount's view") and orphans the inode.
    It uses the metadata record the mount holds for the name, **whatever its age**, when the
    record is a file or a link with an ETag: no `stat` first. A record of a folder, one
    without an ETag, or no record means a `stat`, as before, so an old record never answers
    `EISDIR`. The delete's `If-Match` makes this safe: when the file changed on another mount
    since the record, the batch refuses it (`412`, `ESTALE`). The `unlink` had already
    returned 0, so a line goes to `/.mindmount/errors`, the record is dropped, and the file
    shows again at its next lookup (with the folders above it that a local `rmdir` hid); open
    handles on it get the error at their next `fsync` or `close`. A file already deleted
    elsewhere (`404`) counts as done.
    An `unlink` of a file whose first save is still queued drops that entry: no request.
  - A new entry for a path that has a queued one replaces it and keeps the condition the
    first one was queued with: a put after a delete of a server file is a put with the
    delete's `If-Match` (a new version, so `rm f; echo x > f` is no false `ESTALE`); a delete
    after a put of a server file is a delete with the put's base; a delete after a put of a
    file not yet on the server drops both; a put over a put that must not exist stays "must
    not exist". An entry for a path whose entry is in the batch in flight waits and takes its
    condition from that result when the next batch is built.
  - **The queue in the mount's view.** Until its result is applied, a queued or in-flight
    entry is what this mount shows. A queued delete hides its path: `lookup`, `getattr`, the
    "name is free" checks of `mkdir`, `create` and `rename`, and `unlink` treat it as absent
    without a request, and listings leave it out. On a failed delete the hide ends and the
    server's file shows again. A queued file's write state stays installed after its last
    `release`, so `stat`, `open` and reads on this mount see the buffer; the sender removes
    it once the result is applied and no handle is left. Meanwhile, with no handle left, a
    queued whole file within the inline limit holds its content in memory, not an open temp
    file: the held files cost no open files, and the next change moves the content back into
    a temp file. The memory is bounded by bytes: at most about three full batches, about 192 MiB of
    queued and in-flight file content (a full queue, the batch in flight, and the request
    body of a file that is both in flight and already held). Direct saves of files over the
    inline limit are not counted; each holds its own upload body. A file larger than its
    queued entry counts keeps its temp file until it is queued again.
  - **Ordering.** The sender ends a batch before an entry whose path is at, above or below a
    path already in it. For each put it takes the file's lock only to copy the buffer, and
    again to apply the result (new ETag, content cache, own change; `ESTALE` and a lost
    buffer on a conflict). A write made during the send leaves the file dirty, and its next
    `flush` queues it again.
  - **Send the queue and wait.** `fsync` (any handle, so `sync FILE` works on a read-only
    handle), a rename or move, a truncate of a closed file and `rmdir` that cannot
    answer locally first wait for the batch in flight, send what is queued at once and wait
    for the answer, holding no lock. After the wait, `fsync` saves directly what the queue
    does not take and returns its file's kept error, if any.
  - **Back-pressure.** When the queue holds a full batch while one is in flight, a `flush` or
    `release` that would add an entry, or add bytes to a queued one (a file grown since it was
    queued), waits for room.
  - **Errors.** A rejected item writes a line to `/.mindmount/errors`, with operation `save`,
    `delete` or `create` (a lost exclusive create). The error is kept per inode and returned
    once, by `close` of a handle opened before the failure; otherwise the next `fsync` of the
    file reports it.
  - **A close that waits.** `close` (`flush`) of a handle that wrote, whose queue entry
    carries `If-Match` (an edit of a version this mount saw on the server, including an entry
    already in the batch in flight), sends the queue and waits for the answer, holding no
    lock, as `fsync` does. When the save is refused, that `close` returns `ESTALE`: a program
    that checks `close` learns of a lost edit. It reads the file's shared write state after
    the wait, so it reports even when another handle took the file's one kept error. A wait
    that fails on the network (it may be another batch's failure) returns 0 when the file
    has no lost buffer and no kept error: the sender retries, and a later refusal shows only
    in `/.mindmount/errors`. Unchanged: `close` of a
    new file (`If-None-Match: *`) or of a save with no condition returns before its save; a
    save left to the last `release` stays silent; `unlink`'s delete stays silent; a file
    saved directly (over the inline limit, a replay) waits and returns its own
    error.
  - Cost: for `touch` or `: > f`, and for every other queued save without `If-Match`,
    `close()` returns before the save; a file saved directly still waits for its upload, and
    an edit of a server version costs one batch per `close`. Other mounts and API clients see the created or truncated file a moment after
    `close()` (within the window and one request), and not at all while another descriptor
    keeps the file open (`exec 3>f` keeps the truncation invisible until fd 3 closes).
  - `release` still never uploads written data: a mapping written after the last close
    is discarded and logged, together with any truncate not yet saved.
- After a successful upload, the new size, ETag and content go into the caches. The
  content copy runs in the background, so the new size and times are visible as soon as
  the upload answers; a write during the copy leaves that version uncached. Copies of a
  buffer (into the cache, into an upload body) read by position and never move the file
  offset, which all its descriptors share, since two saves' copies may overlap; a copy
  shorter than the saved size caches nothing, as a cached version is trusted unchecked.
- **Large file work stays off the request threads.** Reading and hashing a buffer for its
  upload, encoding a range delta's literals, a rewrite's signature and diff, and copies into
  or out of the content cache run on Tokio's blocking pool: every kernel request is answered from the
  runtime's workers, so a multi-gigabyte save must not stall `stat` or reads of other files.
- **Buffers belong to the inode, not the path.**
  - `rename` of a file with open handles updates the inode's path; the next upload goes
    to the new path with the same base ETag.
  - If another mount moved or deleted the file, the conditional upload fails with
    `ESTALE` instead of recreating it at the old path.
  - `unlink` of a file with open handles, or a `rename` that replaces it, **orphans** the
    inode: open handles keep reading and writing the buffer (as on Linux), and its
    flushes succeed without uploading, so a deleted file is never recreated. `fstat` and
    `ftruncate` on such a handle answer from the inode and its buffer. Hole reads go by path,
    so before orphaning the inode this mount fetches its holes when an open handle can read
    the buffer (a readable write handle, or a read-only handle reading through it); write-only
    handles (as `>>` opens) never read, so `rm` of a log a daemon appends to fetches nothing. A
    failed fetch is logged and does not fail the `unlink` or `rename`.
  - A file or folder moved into a folder made by `mkdir` makes that folder a server
    folder: it is listed from the server, and `rmdir` of it is `ENOTEMPTY`.
- `truncate` (`setattr` size) goes into an open buffer, or else becomes a cut of a fresh
  partial buffer (nothing loaded) and a conditional save: a delta when the file keeps more
  than the inline limit.
- Writes beyond the server's max file size (5 GiB) return `EFBIG`. A `rename` of a folder with more than the server's `limits.max_subtree_nodes` nodes (100,000) also returns `EFBIG`.

Request counts:

| Operation | Write requests |
|---|---|
| `cat a > b` (a is a file on the mount, b exists and is truncated) | one `copy` request (`If-Match` on b), no bytes uploaded: cat copies a whole file with `copy_file_range`, and a destination of size 0 with no unsaved bytes takes it by reference |
| `cat a > new` (a is a file on the mount) | one `copy` request (`If-None-Match: *`), no bytes uploaded |
| `cat` from a pipe or a non-file into `b` or `new` | one save in a batch (`If-Match` for an existing `b`, `If-None-Match: *` for a new file; the truncation and the content are one change) |
| `python: open(p, "w").write(s)` | one save in a batch |
| `printf 'row\n' >> f`, `f` over the inline limit | 1 `PATCH` carrying about the new bytes; nothing downloaded |
| `printf 'row\n' >> f`, `f` within the inline limit | one save in a batch (the file read from the cache or in one ranged read, saved whole) |
| `dd conv=notrunc` at an offset of a large file | 1 `PATCH` carrying about the written bytes; nothing downloaded |
| Rewrite (`O_TRUNC`) of a large file read through this mount, a small change | 1 `PATCH` (a rewrite delta) |
| Editor-style save (temp file, fsync, rename) | 1 batch (the `fsync` sends it) + 1 move; no extra `PUT` for an exclusive temp file unless its name is on the immediate-claim list |
| `touch new` | one save in a batch (empty) |
| `rm -r` of a server tree | no request per file: the deletes go in batches; `rmdir` answers locally |
| `cp a b` (coreutils 9.0+, any size up to about 4 GiB) | 1 copy request by reference (see "Copies"); no bytes sent or downloaded |
| `ls`, `cat`, `stat` of a name in a folder just made | no request for a name the mount does not know |

A batch is one request, however many files it carries (up to 1,000 or 64 MiB of bodies).

### Copies

`copy_file_range` (FUSE, kernel 4.20+) copies a whole file by reference: the server copies
the source's manifest (or its inline content), and no byte goes through the mount. `cp`
(coreutils 9.0+), Node `fs.copyFile` (libuv 1.39+) and Python 3.14 `shutil` reach it; git,
rsync and Python 3.13 and older write the copy through read and write.

- **A whole-file copy** is a call with `off_in = off_out = 0`, a destination of size 0 with
  no unsaved bytes (nothing written; a pending `O_TRUNC` or create counts as empty), a `len`
  of at least the source's size, and a size that fits `u32` (`fuser` 0.18's
  `ReplyWrite::written`). The kernel caps one call at `u32::MAX` rounded down to the page
  size (`fuse_write_out.size` is 32 bits), so a file over about 4 GiB arrives with a short
  `len` and is not a whole-file copy. There is no continuation across calls.
- **Then the mount**, for a source that is a file: saves the source's unsaved edits first;
  waits, holding nothing, for the queue's pending create, save or delete of the destination
  path (as an immediate claim waits for a queued delete); sends one `PUT` with
  `x-mindmount-copy-source` and `x-mindmount-copy-source-if-match` (the version the source's
  handle shows, or the one just saved), no body, `?manifest`, and `If-None-Match: *` when the
  destination is not on the server, else `If-Match` of the version its empty state replaces
  (for `cp` over an existing file, the version its pending `O_TRUNC` would replace; the
  pending truncate is dropped). The destination's write state becomes the copied version,
  clean: its `close` and last release save nothing, so `cp`'s release never uploads an empty
  file over the copy. Its ranges have the source's chunk ids, so nothing new is cached; its
  manifest is kept. The call answers the source's size.
- **Every other call** (an offset, a short `len`, a destination with bytes, a source that is
  not a file), and every refusal before the copy is sent or by the server (`412`: the source
  changed; `404`: it is gone or unreadable; any other `4xx`; a failed save of the source),
  answers `EOPNOTSUPP`. The kernel then copies that call itself through FUSE read and write
  (`fuse_copy_file_range` falls back to a splice copy), so the program's call succeeds and
  unsaved source bytes are read from this mount. The handler never answers `ENOSYS`, which
  would turn copies off for the whole connection.
- **A copy that may have landed** (no answer after the client's retries, a `5xx`, or a `2xx`
  the mount cannot read) is not `EOPNOTSUPP`, which would claim nothing was copied and let
  the kernel's own copy save over it. The destination's write state is lost, so its `close`
  and last release upload nothing; its record here and the kernel's attributes are dropped,
  so the next `stat` shows the server's file; and the call fails as a save does (`EIO`, or
  `ETIMEDOUT`), with a `save` line in `/.mindmount/errors`.
- **The 64-bit request.** Kernels with `FUSE_COPY_FILE_RANGE_64` send it first; `fuser` 0.18
  does not know the opcode and answers `ENOSYS`, and the kernel then sends the 32-bit
  request for this and every later call on the connection (checked against Linux 7.0's
  `fs/fuse/file.c`).
- The handler uses the source's and the destination's folders, as open, read and write do.

### The base ETag

Every save is conditional on a **base ETag**:

- If this mount has served the file's content before, the base is the ETag of that
  content.
- Otherwise the base is the file's current ETag from its metadata record.

A program that read version 7, while another writer saved version 8, has its save
rejected. A program that overwrites without reading gets last-writer-wins, which is
correct when nothing was read.

**Scope of the guarantee:** a save fails if the file changed on the server since *this
mount* last read its content. The mount does not tell processes apart: one mount is one
actor, typically one agent in one sandbox. (Per-process tracking is not reliable here:
the sandbox runs in a separate PID namespace from the sidecar, and saves often come
from a different descriptor than the read.) If process A read version 7 and process B
on the same mount later read version 8, A's save succeeds against version 8.

### Rename

- `rename` onto an existing file is a server move with `overwrite: true` and
  `target_if_match` set to the target's base ETag. The server keeps the target's node and takes
  the source's content, and it accepts the source's last ETag for the target until the next save.
  So open handles, unsaved writes, ranged reads and base ETags go on with what they have. The next
  open revalidates the cached copy (`304`) and keeps it under the target's version.
- `rename` to a name believed free uses `overwrite: false`; if someone created it in the
  meantime the move fails and the mount returns `ESTALE`.
- A folder rename is a folder move. Renaming a file with its own ACL, or a folder that has or
  contains one, needs write access above it on the server, else it fails with `EACCES`.
- A save or create at or below a path being renamed waits for the rename and then uses
  the new path (see "Lock order").
- Renaming onto a rejected name returns `EPERM`.

### Lost saves

A `412` (or a failed target condition on a move) rejects the save:

- The call returns `ESTALE` ("Stale file handle"): the file changed since this mount saw
  it; re-read and redo.
- A line goes to `/.mindmount/errors` and the log: path, base and current versions, who
  made the other change and when.
- The buffer is discarded. Nothing is overwritten, and no copy is kept.

The `close` of an edit of a server version waits for its save and returns `ESTALE` (see "When
uploads happen", "A close that waits"). A lost save of a new file, a save left to `release` or a
close whose wait failed reaches the program later than a direct one would: `close` returned
before it, so only a handle opened before the failure gets `ESTALE` from `close`, and the next
`fsync` reports it otherwise.

`ESTALE` is returned only from `open` (the file changed between its `stat` and the
version-pinned load of its content; the kernel retries the open once), read (a
version-pinned range that changed), write, `fsync`, `close`, `rename`, `unlink` and
`setattr`, never from lookups. The kernel retries path-based calls (`rename`, `unlink`,
`truncate`) once on `ESTALE`; the retry fails the same condition, so it costs one extra
request and changes nothing.

Retries of conditional writes are safe. Every upload, delta write, delete and move carries
an `Idempotency-Key` (a random id per operation, reused by its retries). If the first
attempt succeeded but its response was lost, the retry fails (its precondition no longer
holds, or the file it deletes or creates is already gone or there) and the server answers
with the original operation's result instead of that error. The client's
retries include reading the response body: a connection cut after the headers is
retried the same way.

**Keys and lost answers in the queue.** Each queued item carries a key, kept with its entry.
After a lost answer (timeout, dropped connection, `5xx` after the client's retries, or a `2xx`
whose body cannot be read, which proves the batch landed) every item
keeps its key and stays queued, and waiters get the error (`EIO` or `ETIMEDOUT`): a batch that
fails as a whole fails every `fsync` waiting on it, including that of a file still queued behind
it. The sender
sends again in the background with backoff (100 ms, doubling, capped at 5 s). A put is sent as
its buffer is now, and an answer whose content hash differs from what was sent is an older
attempt's result, taken as the base for one more save, as below. A key recorded by a batch item replays
for a single `PUT` or `DELETE` with the same key and path, and the other way round. While such
an entry at or below a path is being retried, `rename`, `unlink` and `rmdir` of that path fail
with the wait's error (`EIO` or `ETIMEDOUT`) and change nothing. A lasting failure (the server
down) holds the queue until it ends, as it would hold single requests.

**A whole batch refused.** A `400` means a mount bug (the sender keeps batches valid, and the
caps are constants shared with the server). A `413` is a mount bug or a limit on the path to the
server (a reverse proxy; nginx's default `client_max_body_size` is 1 MiB). There is no second
path: every item of that batch fails, each gets a line in `/.mindmount/errors` naming the
refusal (for a `413`: "the request body is over a limit on the path to the server (a proxy
body-size limit?)"), and the server's error goes to the mount's log. Those files are not sent
again on the mount's own initiative: `fsync` of one returns `EIO` until it is written again, and
shutdown lists it as unsaved (refused). A `401` or `403` fails every item as the single
request would; when it survives the token reload, the batch's files are marked refused the same
way, so they are sent again only once written again.

**A pending upload keeps its key across flushes.** When an upload's outcome stays
unknown after the client's retries (timeout, dropped connection, `5xx`, or a `2xx` whose body
or `ETag` cannot be read, which proves the save landed), the mount keeps its key, the kind of
request it was sent with and whether it asked for the manifest, and the next `flush` or `fsync`
sends the same kind, and the same `?manifest` flag, under that same key, with the same
`If-Match`, the buffer as it is *now* (a replay answers as the first request was answered, so a
save that grew past 8 MiB meanwhile still asks for no manifest under its old key): a pending
`PUT` stays a `PUT`, and **a pending `PATCH` stays a `PATCH`** (a rewrite diffs again, or is sent
as a range delta when its signature was cancelled meanwhile; the half-file rule does not
apply to a retry, and a retried `PATCH` fetches no holes), because the server replays a key
only to the same kind of request. When the answer carries another content hash than the one
sent, or none was sent (a range delta), it may be the earlier attempt's result: the mount
takes it as the new base, keeps the ranges written since the old base (every other byte
equals that result), and saves once more with a new key:
- after a range delta, one more range delta of those ranges, whatever its size (they write
  absolute offsets, so applying them again gives the same bytes);
- after a rewrite delta, one full upload with the expected hash (the signature described the
  old base);
- after a `PUT`, the next save chooses freely.

A lost answer therefore costs about three times the change on the wire (the first send, the
retry, the follow-up). Retried `PATCH` bodies the server answers early (a replay, a `412`) are
read to their end first, up to 8 MiB or 5 s, so the answer is not lost to a connection reset; a
larger retried body answered early can still lose its answer, and the next retry repeats it.
A `rename` or `unlink` of the file first settles such an upload (a commit under the
locks it already holds), because the server replays a key only for the same paths. A hole
read settles it too, then reads pinned to the answered version, so the mount's own committed
save never turns into `ESTALE`.
A false `ESTALE` from a lost response is therefore impossible, and later writes are never
silently dropped by a replay. The retry needs the file to stay open: after the last
close unsaved written data is discarded and listed in `/.mindmount/errors` (see "When
uploads happen").

### Folders

- Folders are implicit on the server: a folder exists while a path under it exists.
  Explicit folder rows (anchors) carry ACLs and need `fs:admin`, so the mount never
  creates them.
- `mkdir` checks the name is free (one `stat`, or none inside a folder just made, see
  "Metadata"), then creates a **local empty folder** in the mount's memory. For `negative_ttl`
  after it, lookups of unknown names inside it answer not found locally; a listing ends that.
  Every process on this mount sees it. When a file is created inside, the folder exists on the server and the
  local note is dropped. An empty folder is invisible to other mounts and gone after a
  restart.
- A folder this mount empties itself (its own `unlink` or `rename` removes the last
  entry below it) stays, as a local empty folder: the mount notes every folder above a
  path it removes or moves away, and when the server then says such a folder is not
  there (lookup, `getattr`, a listing of its parent), it becomes a local empty folder,
  as `mkdir` makes one. No extra request is sent. The note is dropped when the server
  reports the folder (a `stat`, its entry in a listing of its parent, or a listing of
  the folder itself that shows entries), a file lands inside it, or it is removed or
  replaced; a folder rename carries the notes below it. A listing entry with a delete of
  this mount's queued or in flight at or below it does not count as showing entries: `rm -r`
  lists each folder again on its way back up (the kernel opens `..`), and the server still
  lists what it is deleting; dropping the notes then would make the folder vanish under
  `rm` once the deletes land (`fts_read failed: No such file or directory`). A folder
  emptied by another client or mount vanishes, unless this mount removed something from it
  earlier and has not seen the folder on the server since; then it is kept too. A restart
  forgets the kept folders.
- A local folder (kept, or made by `mkdir`) that the server lists as a folder in a
  listing of its parent, because another client wrote inside it, is listed from the
  server from then on; so is a local folder (and every local folder above it) once a
  lookup finds an entry below it. Until then the folder's own listing shows only this
  mount's entries. A listing adds the local entries that were local when it was asked for,
  not only those local when the server answers: a new folder whose first file lands
  meanwhile is in neither half otherwise, and `rm -r` would skip it (`ENOTEMPTY` above it).
- `rmdir`: a local empty folder is forgotten; a server folder with files returns
  `ENOTEMPTY`; an anchor returns `EPERM` (managed through the API). A folder that holds
  a kept empty folder is not empty. `rmdir` of a kept folder costs one `stat` while the
  mount has not looked it up since emptying it, and no request once it is local. `rmdir` of
  a server folder answers locally, with no request, when every entry of the folder's last
  listing fetched by this mount (the `opendir` that `rm -r` does) was removed by this mount (a
  queued or sent delete, or a folder removed this way): the folder is forgotten and hidden
  like a queued delete until the deletes below it are applied, and the implicit folder
  vanishes on the server when its last file goes. If a delete below it fails, the file shows
  again and so do the hidden folders above it. Otherwise `rmdir` sends the queue, waits, and
  runs the check above. A file another client writes into the folder meanwhile shows on the
  next listing.
- `unlink` is a `DELETE` with `If-Match` of the base ETag, queued and sent in a batch (see
  "When uploads happen").
- `rm -r` works through `unlink` and `rmdir`.

### Links

- Server links appear as **symlinks**, matching the server's `lstat`-style stat.
  `readlink` returns the target relative to the link's folder when the target is inside
  the mount root.
- A link whose target is outside the mount root (only possible with `--root`) must never
  resolve on the host (owner decision H-2). An absolute server path would: the kernel
  resolves it against the host's root, so `/etc/x` on the server would reach the host's
  `/etc/x`. Its `readlink` text is instead relative and points into the status folder,
  `[../…/].mindmount/outside-root/<target without its leading slash>`, climbing one `..` per
  folder between the mount root and the link. A link at `/l` under root `/r` to
  `/elsewhere/x` reads `.mindmount/outside-root/elsewhere/x`; one at `/a/b/l` reads
  `../../.mindmount/outside-root/elsewhere/x`. Lookups below the status folder answer
  `ENOENT`, so the symlink always dangles while the server path stays visible. Choose a
  wider `--root` to include link targets.
- `symlink` and `link` (hard links) return `EPERM`: links are admin-managed.

### Permissions and modes

- Files show `rw-r--r--` when `can_write`, else `r--r--r--`; folders `rwxr-xr-x` or
  `r-xr-xr-x`. An executable file has an `x` for every `r`; `--no-exec` hides it
  (`2026-12-27-executable-files.md`).
- With `default_permissions`, the kernel returns `EACCES` for writes to read-only entries
  without a request. A server `403` also returns `EACCES`; the server stays the
  authority.
- `create`, `mkdir` and `unlink` in a folder whose fresh record says it is not writable answer
  `EACCES` at once, for root too (the kernel skips mode bits for root), with no request.
  A folder without a fresh record, or one local to the mount, is not refused here.
- `chmod` stores whether a file is executable (its owner's `x` bit). Other mode bits, `chown`
  and timestamp changes succeed and are not stored, so `cp -p` and editors work.
- **Ownership and access across containers.** The mount uses `allow_other` (allowed for
  a root mounter; a non-root mounter needs `user_allow_other` in `/etc/fuse.conf`), so
  the sandbox's user can reach it. Every entry is shown as owned by `--uid`/`--gid`
  (default: the mount process's user), set to the sandbox's user so
  `default_permissions` grants it the shown modes. Any user in the sandbox container
  can use the mount with the token's permissions; this is intended (the sandbox is the
  actor).

### Rejected names

A configurable pattern list; the defaults:

- Dependency and build folders: `__pycache__`, `.tox`, `.mypy_cache`,
  `.pytest_cache`, `.cache`. (`node_modules`, `.venv`, `venv`, `target` and `.git` are allowed: with
  group commit, installing into the mount works.)
- Editor scratch files: `*.swp`, `*.swo`, `*~`, `.#*`, `4913`.

Creating (or renaming onto) a matching name, or anything under a matching folder,
returns `EPERM` with no request. Existing server entries with such names stay visible
and usable; patterns only apply to creation. Expected effects: Python skips writing
bytecode; vim warns once that it cannot create a swap file, then edits and saves
normally.

## Status folder

`/.mindmount/` at the mount root is virtual, read-only (`EROFS` on writes), served from
memory, hidden from listings and `grep -r`. A server entry named `.mindmount` at the
mount root is hidden from the mount and cannot be created through it.

- `errors`: the last 100 problems, one line each (time, operation, path, error, detail),
  e.g. lost saves with both versions. The same lines go to the mount's log. A line that
  repeats the previous one's operation, path and error within 1 s is dropped.
- `status`: server reachable, time of last successful request, token expiry, dirty
  buffer count, `queued: <entries>` (saves and deletes waiting in the queue),
  `batch in flight: <items or 0>`, cache usage, and the change feed's lines:
  `feed: connected|reconnecting|refused` (`refused`: the server answered the last attempt
  `503`), `feed folders: N` (folders subscribed), `feed cursor age: N ms` (since the last
  cursor's snapshot as trust counts it, the longest network time included; `none` before the
  first), `answers trusted by feed: N` (answers used past
  the 1 s freshness because the feed kept them) and `repeat requests in subscribed folders: N`
  (`stat`s and listings for a path whose answer the mount held, in a confirmed folder: the
  repeats the feed did not save). Health checks read it; if the mount process is dead,
  reading it fails, unlike an empty folder.

`statfs` (`df`, free-space checks) is answered from memory with a synthetic capacity:
1 TiB in 4 KiB blocks, all free, 2^32 − 1 free inodes, names up to 255 bytes. The server
has no fixed capacity, and tools that check free space before writing then go ahead.

## Errors and failures

| Server / transport | Error number |
|---|---|
| `404` | `ENOENT` |
| `403` | `EACCES` |
| `412` on a save or move | `ESTALE` (+ error line) |
| `412` on an exclusive create | `EEXIST` |
| `409`, wrong kind in the way | `ENOTDIR` / `EISDIR` / `EEXIST`, by operation |
| `400`, invalid name or path (a name or path too long, or a path deeper than 128 segments, is `ENAMETOOLONG`) | `EINVAL` / `ENAMETOOLONG` |
| `413` | `EFBIG` |
| `401` | re-read token, retry once; then `EACCES` (+ error line) |
| `5xx`, connection error | `EIO` (+ error line) |
| timeout | `ETIMEDOUT` (+ error line) |

- **A refused edit:** `close` of an edit of a server version returns `ESTALE` when its save is
  refused (see "When uploads happen", "A close that waits").
- **Timeouts:** metadata calls 10 s; downloads fail after 10 s without progress; an
  upload's deadline is computed from its size and a minimum rate (the HTTP client
  cannot detect a stalled upload); a `PATCH`'s from the result's size, not the delta's, since
  the server's work (a copy, a rehash of shifted blocks) grows with the file.
- **Interrupts:** `fuser` does not handle `FUSE_INTERRUPT` (it answers `ENOSYS`, and the
  kernel stops sending interrupts). Ctrl-C on a hung request ends at its timeout (up to
  about 30 s with retries); `SIGKILL` ends the process at once.
- **Retries:** GET, stat and list retry on connection errors, `5xx` and `503`, up to 3
  attempts with backoff. Writes retry only when they carry an `Idempotency-Key` (the
  mount always sends one), each retry reusing it.
- **Server down or hung:** calls fail after their timeout. A failed upload keeps its
  buffer while the file stays open, so a later `fsync` or `close` retries it; after the
  last close the written data is discarded and listed in `/.mindmount/errors`. At most 64
  requests in flight; one slow file never stalls the rest of the mount. While the last
  request failed within 5 s, a `getattr` of the mount root answers from its last record
  at once (one refresh runs in the background), so the status files stay quick to
  reach.

## Known limitations

- The mount keeps an inode and a small per-file entry (`FileTable` facts) for every path
  it has seen until it exits: FUSE `forget` is not honoured. Orphaned inodes (a path that
  was replaced, or changed kind) keep their entry too. Metadata records are the exception:
  they are pruned (see "Metadata"). A long-running mount over a large tree grows slowly.
- The cold 50 MB read measures 0.36–0.43 s (116–141 MB/s), short of the ≥ 150 MB/s
  target (docs/guide/performance.md, "Mount benchmark", has the runs). Range requests no longer gate the
  reader (four ranges are read ahead); what remains is the kernel's read path: FUSE
  cannot raise read-ahead above the kernel's offer (128 KiB by default), so a sequential
  read is about 400 FUSE round trips of 128 KiB. A larger backing-device `read_ahead_kb`
  or larger FUSE reads (`max_pages`) would be needed; not done in v1.

- A create inside an empty folder that a rename is replacing is not held back (only the
  rename's source is).
- A large file saved remotely while open: the mount answers the next range read with
  `ESTALE`, but ordinary (page-cached) reads surface it as `EIO`, because the kernel
  reports any failed page read as `EIO`. `O_DIRECT` reads surface `ESTALE`. Either way no
  mixed bytes are returned and `/.mindmount/errors` records the conflict.
- **A hole read fails once another writer replaced the base**, also for a read-write handle
  with no changes (SQLite reading a database another agent writes): `ESTALE`, and the handle
  must be reopened. Several writers of one database across mounts are not supported; there is
  no cross-mount locking anyway. Processes on the same mount share one write state and are not
  affected.
- **A reader opened before the writer** (a read-only handle opened through ranges before this
  mount opened the file for writing) stays pinned to its version and reads `ESTALE` (`EIO`
  through the page cache) after this mount's own save, as for a save by another writer; only
  handles opened while the file is being written read through its buffer. Reopen to read the
  new version.
- **A write-only open after another writer's change** serves the old version through the
  buffer: its base is the version this mount served, so reads through the buffer and `fstat`
  show the old content and size until the save fails with `ESTALE`.
- **A rewrite is a full upload** when the file was not read through this mount, when one of
  its ranges was evicted before the `O_TRUNC`, or when it is rewritten in place without a
  truncation (every byte written counts as changed). A second rewrite right after the first
  can diff: the first save warmed the cache with every range it held.
- **A save of a database-like file writes only the 4 MiB chunks it touches**: a delta keeps the
  chunk ids of the blocks it leaves in place, so an append or a commit to one place costs about
  one chunk. Scattered writes still rewrite every block they touch (256 random 4 KiB writes
  into 1 GiB touch about 162 of its 256 blocks, about 650 MiB of object storage, none of it
  sent by the mount), and an insert near the top of a file rewrites every later block.
- **A file over about 4 GiB is not copied by reference**: one `copy_file_range` reply cannot
  carry its size, so the kernel copies it through read and write, a full upload. Only a call
  that covers the whole file is a copy by reference; other tools write the copy.
- **`>>` onto a file within the inline limit** reads it (from the cache, or one ranged read) and
  saves it whole through group commit: deltas are for files over the inline limit.

## Server and client changes

### Server

1. **`can_write` in `read-batch` metadata.** Stat and list entries already carry it.
2. **Move target condition.** `POST /v1/move` accepts `target_if_match`. With
   `overwrite: true` the target is replaced only if its ETag matches; with
   `overwrite: false` an existing target fails as today. A failed condition returns
   `412 version_conflict`. Checked inside the move's transaction, under its locks.
   `target_if_match` without `overwrite: true` is `400`: it would never be checked.
3. **Delta write.** `PATCH /v1/files/{*path}` with `If-Match` (required) and a librsync
   delta against that version as the body; the server builds the new content from the old
   content and the delta, block by block (a block the delta leaves in place keeps its chunk;
   every other block is a new chunk), and stores it exactly as a `PUT` of the full content
   would be. An optional `x-mindmount-content-hash` (also on
   `PUT`) is checked against the result: `422 content_mismatch` stores nothing. It replaced
   an earlier append route. Design: `docs/specs/2026-11-15-large-file-writes.md`.
4. **Resumable subtree reads.** `read-batch` prefix mode accepts `cursor` (resume after
   the last path, in path order on the existing index) and `inline_max_bytes` (larger
   files return metadata only; `0` gives a pure recursive metadata listing; it also
   applies in paths mode). With `include_links_and_anchors` (default `false`, so existing
   callers still get files only), links whose target the caller may see and readable
   anchors appear as entries under the existing concealment rules; an unreadable anchor
   is left out, and readable content below it still appears. A cut response's summary
   carries `next_cursor`, the last entry's path; it is absent once the walk is complete.
   The cursor must lie under the prefix (`400` otherwise). A paging request (one with a
   cursor or `include_links_and_anchors`) whose `max_bytes` cannot hold the next entry is
   `413`, since an empty page could not move the walk on. `cursor` and
   `include_links_and_anchors` are `400` in paths mode.
5. **`If-Match` on `GET`.** A read (including ranged) with `If-Match` returns `412` when
   the file's ETag differs. Today only `PUT` and `DELETE` honour it.
6. **`Idempotency-Key`** on `PUT`, `PATCH`, `DELETE` and move. The server records the key
   with the operation's result (status and response body) in its own table
   (`idempotency_keys`), in the same transaction as the change; `changes` rows cannot
   rebuild an ETag. Each record also names the operation's kind (`PUT`, `PATCH`, delete,
   move; a `PATCH` is its own kind) and the paths it names. When a keyed request fails
   the way a retry of a completed operation fails — `412 version_conflict`, `404
   not_found` (a retried `DELETE` or move) or `409 already_exists` (a retried
   `If-None-Match: *` create) — and a result recorded within a retention window
   (default 24 h, pruned by the background jobs) has the same key, the same caller, the
   same operation kind and the same paths, the server returns that result instead.
   Before replaying it checks again that the caller can still write every path the
   operation names; if access was lost, there is no replay and the request's own error
   stands. Keys are only looked up on that failure path.

Each change gets tenant-isolation, concealment and concurrency tests in the existing
suites, and OpenAPI entries.

### Client (`mindmount-client`)

- `put` with `If-Match` / `If-None-Match: *`; conditional `GET` returning not-modified;
  `Range` reads pinned with `If-Match`; `patch` (a delta write, its deadline from the
  result's size); the expected content hash on `put` and `patch`; move with `target_if_match`;
  `read-batch` prefix stream with cursor; an `Idempotency-Key` on every write, reused
  by its retries.
- Per-call timeout and transfer stall timeout; retries with backoff for reads, and for
  writes only when they carry an idempotency key (the mount always sends one). Deadlines are set per call, not as one global read timeout:
  metadata calls have a total deadline, content reads must receive their headers within
  the stall timeout and then each body chunk within it, and an upload of known length
  gets a deadline from its size and a minimum rate.
- `Auth` can read a token file and reload it.

The existing CLI commands keep working and gain the timeouts.

### Delivery

- The `Dockerfile`'s `mount` target: Debian slim with `fuse3`; it holds
  the `mindmount` binary.
- An example compose with the sidecar layout: a named volume, the mount container
  (`/dev/fuse`, `SYS_ADMIN`), and an unprivileged workload container.
- docs/guide/deploy/kubernetes.md: Kubernetes layout — native sidecar (init container with
  `restartPolicy: Always`), `mountPropagation: Bidirectional` on the sidecar (requires
  `privileged: true`) and `HostToContainer` on the workload, a startup probe reading
  `/.mindmount/status`, and the stale-mount behaviour after a sidecar restart.
- Starting from a FUSE file descriptor passed in by a node-level driver (the pattern
  that removes `privileged`) is checked for feasibility in `fuser`, documented, not
  built.

## Testing

Real mounts run only in throwaway Linux containers with their own compose project and
database, never on a developer's machine.

1. **Core tests, no kernel.** `MountCore` in-process against a real server
   (testcontainers: Postgres + s3mock): inode bookkeeping, cache freshness and
   invalidation, base-ETag rules, lazy and exclusive create, the partial buffer (opening
   fetches nothing, hole reads, range and rewrite deltas, the save choice), the error
   mapping, rejected names, local empty folders, retries after a lost response for each
   write kind (upload, delta write, delete, move), commit-on-flush for create and truncate,
   write-then-rename-then-close, write-then-unlink-then-close, replacing an open file,
   a reader seeing unsaved writes (new and existing file), concurrent opens sharing one
   buffer, a rename or unlink racing a paused upload, a lost response followed by more
   writes, two mounts sharing a cache folder, bounded memory for a partial write,
   token reload, the status folder. Run in normal `cargo test`, including on
   macOS.
2. **Server and client tests** for each server change, following the existing
   isolation, concealment and concurrency suites.
3. **Real-mount e2e** (`docker/mount-e2e/`, own compose project, `/dev/fuse` +
   `SYS_ADMIN`):
   - Behaviour: append, partial overwrite, `touch`, `: >`, `cat > new`, `mkstemp` +
     `fchmod` + `os.replace`, editor-style save, `sed -i`, a vim save, an openpyxl-style
     truncating write, `head`/`tail` on a 50 MB file (bytes fetched ≈ 1 MiB), `>>` onto and
     `dd conv=notrunc` into a 20 MiB file (one `PATCH`, nothing downloaded), a rewrite after a
     read (one `PATCH`), SQLite commits on a database over the inline limit (deltas; the
     server's copy passes `PRAGMA integrity_check`), each checked against the server's bytes
     and content hash, 20,000
     entries listed, folder move, `rm -r`, `mkdir -p` then write, `npm install`
     rejected, read-only modes, links as symlinks.
   - Two mounts: changes visible within 1 s with no torn reads; a lost save returns
     `ESTALE` and is logged; a remote save between two range reads of a large file
     returns `ESTALE` rather than mixed bytes.
   - Change feed across two mounts: a polling loop, a folder quiet for 60 s and a
     read-then-write script each see the other mount's change within 1 s (no refused save);
     a drained server, a killed server and a connection cut with no close lose no change,
     and no answer lags the other mount's latest save by more than 1.1 s.
   - Failures through toxiproxy: latency, server stopped, server hung, Ctrl-C on a hung
     read (ends at its timeout); recovery without remount.
   - Sidecar layout: shared named volume to an unprivileged workload running as a
     non-root user (`--uid`/`--gid` set to it), which can read and write; killing the
     sidecar makes `/.mindmount/status` fail; a restart clears the stale mount.
   - `fsx` (random operations against a reference copy) and a `pjdfstest` subset
     excluding unsupported features (modes, owners, hard links, special files).
4. **Smoothness benchmark** in the e2e stack:

   | Operation | Target |
   |---|---|
   | `ls -l`, 20,000 entries | ≤ 1 s, ≤ 20 `list`, ≤ 3 `stat` per started second (path revalidation), nothing else |
   | `find`, 5,120 files in 585 folders | ≤ 0.5 s (estimate; 1.5 s without subtree reads) |
   | First `grep -r`, 5,120 files | ≤ 2 s |
   | Repeat `grep -r` | ≤ 1.5 s, metadata-only subtree pages, no content re-transfer |
   | Editor-style save | ≤ 5 requests |
   | 50 MB read | ≥ 150 MB/s cold; repeat from cache: no content `GET` or range, at most 1 `stat` |
   | `stat` of a cached entry | 0 requests |
   | `>>` append to a 15 MB file | 1 request (`PATCH`), body ≈ new bytes |

**CI:** core, server and client tests run in the existing workflow. The e2e suite and
benchmark run as a separate Linux job on mount, client or server changes (GitHub's
Ubuntu runners provide `/dev/fuse` and privileged containers).

## Open questions for the plan

- Shared writable `mmap` behaviour without writeback cache: verify with `fsx` mmap
  operations; if unsupported, document it and exclude those operations.
- The exact "recursive pattern" heuristic (number of `opendir` calls and window).
- Whether `fuser` can start from a passed-in FUSE file descriptor.

## Future work

- A local layer for dependency folders and scratch files, if rejecting proves too
  strict.
- FUSE passthrough (Linux 6.9+) for cached content.
- macOS support (FUSE-T or NFS) for local development.
- Keeping the opened version readable for open handles after a remote save (needs
  per-reader blob retention).
- Per-process conflict tracking, if one mount ever serves several independent actors.
- One upload instead of two for shell redirection (needs a "no more writes" signal
  FUSE does not provide).
