# Glossary

Terms that are specific to mindmount, or that mean something narrower here than in
general use. Industry terms (ACL, JWT, FUSE, RLS, S3, ETag, tenant, scope, …) keep
their usual meaning and are not defined here. Issues, specs and PRs use these terms or plain
English. A new internal term is added here first.

- **ACL carrier (carrier)**: a file or anchor that has its own ACL. Every other file and
  folder uses the ACL of its nearest carrier above it; a carrier with no entries is open to
  admins only. The root `/` is always a carrier.
- **Actor**: who did the work of a change: the token's `act.sub` (a signed claim the token
  issuer sets), else the principal. It never grants or limits anything.
- **Admin**: a caller whose token has the `fs:admin` scope. Admins manage links, anchors,
  ACLs, history policies, history purges and tenant settings, and are not limited by ACLs,
  but are still limited by the token's paths.
- **Anchor**: a stored folder row. Folders are normally implicit; an anchor exists only
  where a folder needs to carry an ACL, a history policy or history stamps (when its history
  started or ended), or to be a link target.
- **Backend**: how the mount reaches the kernel: `fuse` (the Linux default) or `nfs`
  (the macOS default: a small NFS server inside the mount process, mounted on `127.0.0.1`).
  The `--backend` flag chooses it; the core behind both is the same.
- **Baseline**: the version a file gets when a policy change makes its folder versioned (on,
  or `inherit` or removal of an `off` anchor under an `on` one): a copy of its content as it
  is then, keyed by the file's newest change. A save never merges into it.
- **Batch**: one `POST /v1/batch` request: an ordered list of puts and deletes of small files,
  run in one transaction, with one result per item. A rejected item is rolled back alone; the
  others are written.
- **Benchmark profile**: the network delays a mount benchmark run adds with toxiproxy. Three
  exist: local (no delay), cloud-like (about 1 ms to Postgres and 20 ms to S3) and remote mount
  (cloud-like plus 50 ms between the mount and the server). The real-S3 run is the cloud-like
  profile with a real bucket in place of the S3 container and its 20 ms delay.
- **Caller**: the identity a request runs as: tenant, principal, groups, scopes and paths.
  It comes from the JWT; in open mode it is always root.
- **Change**: one row of the audit log, such as `create`, `write`, `move` or `acl`.
- **Change feed**: the one websocket a mount keeps to the server (`GET /v1/feed`). The
  server sends a line for each change in the mount's subscribed folders, and a feed cursor
  about every 250 ms. While it is connected, the mount answers from its cache in those folders
  with no request.
- **Chunk**: one 4 MiB block of a file over the inline limit, stored as its own S3 object
  (the last chunk of a file can be shorter). A chunk never changes: a save writes new chunks
  for the blocks it changes and keeps the others by reference. Chunks are shared only by
  reference (a version, a restore, a copy), never by hash and never across tenants. A chunk is
  deleted only after no file and no version holds its chunk id (see "Delete queue").
- **Chunk id**: a chunk's random identity (UUID v4), never reused. Its S3 key is
  `{prefix}/tenants/{tenant}/chunks/{chunk id}`. Anyone who can read the file can see its
  chunk ids; no route takes a chunk id.
- **Content cache**: the mount's copy of file content on local disk, kept under
  `--cache-dir`, so a file read twice is downloaded once. A file up to 8 MiB is kept whole,
  keyed by its version (node id and version, from its ETag). A larger file is kept by 1 MiB
  ranges of its chunks, keyed by (chunk id, range index) through the file's manifest, so a
  chunk another save did not change is not downloaded again. Content for a key never
  changes, so a cached copy needs no check.
- **Content hash**: a file's identity (`content_hash`): the Dropbox content hash, SHA-256 of
  each 4 MiB block, then SHA-256 of those block digests in order. It is not the `sha256sum` of
  the file. The server computes it for every write; a write that sends the expected hash
  (`x-mindmount-content-hash`) is refused with `422 content_mismatch` when it differs.
  `mindmount hash <file>` prints it for a local file. The block hashes of a file over the
  inline limit are its chunks' (its manifest), so a change to some blocks rehashes only those.
- **Delete queue**: chunk ids a file or a version dropped (the `object_deletes` table): every
  write, delete, move, restore, expiry or purge that takes ids out of a row queues them, with
  no lock, whether or not another row still holds them. After a grace period the delete
  worker checks each id (`mindmount_unused_chunks`) and deletes the object only when no file
  and no version holds it; the row of an id still held is dropped.
- **Delta write**: a `PATCH` of a file whose body is a librsync delta against the version
  `If-Match` names: literals carry new bytes, copies take ranges of that version. The server
  builds the result in 4 MiB blocks and stores it under a `PUT`'s rules (inline within the
  inline limit, same history and idempotency rules). A block the copies take whole from the
  base at the same position keeps that base chunk; every other block is a new chunk. So a
  change to a large file sends, and writes, only the blocks it touches.
- **Dirty file**: a file open in the mount whose written data is not saved to the server
  yet. Example: after `write()` and before `close()`. On the `nfs` backend a file is dirty
  from its first write until its save, which comes after the idle time (`nfs_save_idle_ms`),
  not at `close`. After `close()` a new file's save, a save left to the last release, or a
  save whose close wait failed may still wait in the group commit queue.
- **External key**: an optional stable key a client gives a file, unique in the tenant, so
  it can find the file again whatever its path.
- **Feed cursor**: the position of a mount in the change feed: a Postgres snapshot, opaque to
  the mount. Any server instance resumes a mount from it. The mount trusts its answers only
  until `metadata_freshness` (1 s by default) after the last cursor's snapshot was taken.
- **Feed line**: one message on the change feed about one path or folder: the path's new state
  as `stat` would answer it for the mount's token, its absence, a request to list a folder
  again, or the end of a subscription.
- **Folder prefetch**: the mount's listing of a folder after the second lookup miss in it
  within 1 s. For 1 s from when it was asked for, lookups in that folder answer from it.
- **Folder subscription**: a folder path a mount named on its change feed, because it holds
  answers there. It ends 20 s after the folder's last use. Folders at or below a link cannot be
  subscribed.
- **Folder version**: the record of when a folder existed while its parent was versioned,
  from its first entry (a file, a link or an anchor) to its last (`folder_versions`). A
  point-in-time view of a folder reads its subfolders from these rows.
- **Group commit**: the mount's way of saving: saves and deletes wait in a queue for up to
  `group_commit_window_ms` (10 ms by default) and go to the server together, as one batch.
- **History policy**: whether the changes of the files below a folder keep versions: `on`
  (with a history window), `off`, or inherited from the nearest anchor above that sets one.
  The root sets none, which counts as off. A folder is versioned now when its policy is on.
- **History start**: when history last turned on for a folder (`history_since` on its
  anchor). An anchor that overrides an on policy above it, say to change the window, keeps
  the start it inherited. History end (`history_until`) is when it last turned off.
- **History window**: how many days (1 to 365, 30 by default) a version is kept once its state
  ended, copied onto each version when it is made.
- **Immediate-claim list**: the mount's list of name patterns (default `*.lock`) whose exclusive
  create claims the name on the server at once, so lock files stay exclusive across machines.
  Other exclusive creates are checked when their first save reaches the server.
- **Implicit folder**: a folder that exists only because something is stored under it. It
  has no row of its own and disappears when its last entry goes.
- **Inline content**: any file, text or binary, whose body ends within the tenant's inline
  limit (256 KB by default), stored directly in Postgres instead of as chunks, by the upload
  rule: text (valid UTF-8 without NUL) in the `content_text` column, anything else in
  `content_bytes`. Only text inline content is searched by server grep and returned by
  read-batch.
- **Job lock**: the transaction-scoped advisory lock one server instance holds while it runs
  a background job, so a job runs on one instance at a time while the lock holds. Each job
  has its own lock, and its schedule is a row in `job_runs`.
- **Link**: an entry that points at a file or anchor elsewhere in the tenant. Access is
  checked on the target, and search follows it only if it was made with `traverse: true`.
  The mount shows links as symlinks.
- **Lock**: mindmount has three kinds; it has no leases and no locks a client holds across
  requests. Path locks and mount file locks are short-lived; a job lock lasts one job run.
  - **Path lock**: each write takes a Postgres advisory lock on its path (exclusive) and on
    every folder above it (shared) for the length of its transaction, so writes, moves and
    ACL changes on the same paths happen one after another.
  - **Job lock**: see above.
  - **Mount file lock**: inside the mount, one in-process lock per file while its write
    state, upload or name changes.
  File locks a program takes on the mount (`flock`, `fcntl`) are not sent to the server, so
  they do not reach other mounts or API clients.
- **Local-only name**: a name (`.DS_Store`, `._*`, …, the `local_only_names` setting) whose
  new entries are kept in the mount's own work folder: they show in listings of that mount,
  are never sent to the server and are gone when the mount stops.
- **Manifest**: the list of a file's chunks in order, as chunk ids (`chunk_ids`) with their
  block hashes (`content_blocks`), stored on the file's row and on each of its versions.
  Chunk i holds bytes i × 4 MiB up to (i + 1) × 4 MiB. One chunk id can appear in many
  manifests.
- **Mount**: the `mindmount mount` command, and the folder it serves. It shows a tenant's
  files (or one subtree) as an ordinary folder, so any program can read and write them. It
  runs on Linux through FUSE and on macOS through NFS (see **Backend**).
- **Node**: one stored entry: a file, a link or an anchor. Implicit folders are not nodes.
- **Open mode**: the server setting `auth.mode = "none"`, for local development only. The
  tenant comes from the `x-mindmount-tenant` header; every request runs as root (an admin
  that ACLs do not limit).
- **Partial buffer**: the mount's copy of a file open for writing: a temp file as long as
  the file that holds only the bytes written and the bytes read from the version the next
  save replaces (its base). Opening fetches nothing; a read fetches the ranges it needs
  from that version first, and never over written bytes. Every write handle on the file in
  one mount shares it.
- **Paths (token paths)**: an optional list of path prefixes in the token. The caller can
  reach nothing outside them, not even through a link, and admins are limited too.
- **Pending upload**: a new chunk being written, its id registered (the `object_uploads`
  table) before its first byte, a few ids per statement. The write that stores the chunks
  removes their rows in its transaction; a write that never commits queues them (see
  "Delete queue"), so they are found and deleted without listing the bucket.
- **Point-in-time view**: a folder as it was at a change or a time (`list?at=`), one level:
  the files and folders directly in it then. It is refused where history did not cover that
  moment (before a history start under it, after history was turned off there, or where
  history was never on).
- **Principal**: an identity that permissions are granted to: a user, a group, or everyone
  in the tenant (ACL entries name one). A request's principal is the token's `sub` (`root` in
  open mode); the audit log records it on every change.
- **Range delta**: the delta write the mount sends for appends, writes at offsets and cuts
  of a large file: a copy of the base for every range not changed since it, a literal for
  each changed range. Built from the partial buffer's ranges alone (no diff, no download),
  and sent without an expected content hash.
- **Read rule**: how the server finds a file's bytes: `content_bytes` if set, else the
  chunks of its manifest (`chunk_ids`), else `content_text`. So `content_text` is the file's
  content only when the other two are empty; otherwise it is searchable text only.
- **Read session**: the `nfs` backend's stand-in for an open file for reading: NFS has no open,
  so the backend keeps one core read handle per file, closed after the idle time and valid
  only for the version it opened.
- **Restore**: writing a file's or folder's content as it was at a moment back as new
  versions (`POST /v1/restore`); it never rewrites history, so a restore can be undone. A
  restored file copies the version's manifest (its chunks are shared) or its inline bytes, so
  no S3 call runs. A
  deleted file comes back with its own node id (an undelete), and its history continues.
- **Resumed version**: an ended version made current again when history turns back on for
  its file and nothing changed the file since; no baseline is needed then.
- **Rewrite delta**: the delta write the mount sends for a large file opened with `O_TRUNC`
  (or cut to 0) and written again: `fast_rsync`'s diff of the new content against a
  signature of the base, computed from the content cache only. Sent with the expected content
  hash; a base not wholly cached, or a diff of half the file or more, is a full upload.
- **Save**: the mount sending a file's written data to the server. It happens on `close`
  and `fsync` (on the `nfs` backend, when the file has had no write for
  `nfs_save_idle_ms`); a file only created or truncated is saved when its last descriptor
  is released. `close` of an edited file waits for its save; a new file's save may wait in
  the group commit queue for a few milliseconds after `close` returns.
  A save succeeds only if the file is still the version the mount last saw. A save of a
  file over the inline limit is a delta write (a range delta or a rewrite delta) when the
  delta is less than half the file; otherwise it is a full upload.
- **Searchable text**: the text server grep searches for a file, kept in the file's
  `content_text` column. Today it is the content of a small text file; later it will also
  be text extracted from a binary document (a docx turned into markdown). By the read rule
  it is served as the file's content only when the file has neither `content_bytes` nor
  chunks.
- **Status folder**: the read-only virtual folder `/.mindmount/` at the mount root. Its
  `status` file reports the mount's health and its `errors` file lists recent problems,
  such as saves that failed.
- **Tenant settings**: per-tenant options set by an admin through `/v1/tenant/settings`,
  such as the inline limit.
- **Trust cursor**: the feed cursor a mount held at a folder's first use since its
  subscription began. The folder's catch-up starts there, and once the server confirmed the
  folder, an answer in it whose request was sent after the mount received that cursor stays
  valid past 1 s while the cursor keeps arriving.
- **Upload rule**: where a written body is stored. A body that ends within the tenant's
  inline limit is stored in Postgres: UTF-8 without NUL in `content_text`, anything else in
  `content_bytes`. A larger body goes to S3 as new 4 MiB chunks (a manifest).
- **Version**: a stored state of a file in its history, made by each change of the file in a
  folder whose history is on (a save, create, delete, move or restore; saves by one principal
  and actor in one minute merge into one version). Each version keeps its own copy of inline
  content, and its own copy of the manifest, whose chunks it shares with the live file and
  other versions; a delete version has no content.
- **Version number**: the counter of a file's changes. It goes up on every write, edit or
  metadata change of the file, and the ETag names it. Example: a conditional save with
  `If-Match` on version number 3 fails if someone already wrote version number 4.
- **Write session**: the `nfs` backend's stand-in for an open file for writing: NFS has no
  open or close, so the backend keeps one core write handle per file and closes it, which
  saves the file, when no write has reached the file for `nfs_save_idle_ms`.
