# Glossary

Terms that are specific to mindmount, or that mean something narrower here than in
general use. Industry terms (ACL, JWT, FUSE, RLS, S3, ETag, tenant, principal, scope, …) keep
their usual meaning and are not defined here. Issues, specs and PRs use these terms or plain
English. A new internal term is added here first.

- **ACL carrier (carrier)**: a file or anchor that has its own ACL. Every other file and
  folder uses the ACL of its nearest carrier above it; a carrier with no entries is open to
  admins only. The root `/` is always a carrier.
- **Actor**: who made a change, as recorded in the audit log. It is the principal of the
  request that made it.
- **Admin**: a caller whose token has the `fs:admin` scope. Admins manage links, anchors,
  ACLs, snapshot settings and tenant settings, and are not limited by ACLs, but are still
  limited by the token's paths.
- **Anchor**: a stored folder row. Folders are normally implicit; an anchor exists only
  where a folder needs to carry an ACL or a snapshot setting, or to be a link target.
- **Batch**: one `POST /v1/batch` request: an ordered list of puts and deletes of small files,
  run in one transaction, with one result per item. A rejected item is rolled back alone; the
  others are written.
- **Benchmark profile**: the network delays a mount benchmark run adds with toxiproxy. Three
  exist: local (no delay), cloud-like (about 1 ms to Postgres and 20 ms to S3) and remote mount
  (cloud-like plus 50 ms between the mount and the server). The real-S3 run is the cloud-like
  profile with a real bucket in place of the S3 container and its 20 ms delay.
- **Blob**: file content stored in S3 storage instead of in Postgres. A blob is named by the
  SHA-256 of its bytes, so files with the same content in one tenant share one blob. A blob
  no file or snapshot uses is removed by a sweep.
- **Caller**: the identity a request runs as: tenant, principal, groups, scopes and paths.
  It comes from the JWT, or from headers in open mode.
- **Change**: one row of the audit log, such as `create`, `write`, `move` or `acl`. Its
  number (the change id) also names the snapshot taken with it.
- **Content cache**: the mount's copy of file content on local disk, kept under
  `--cache-dir` and checked against the file's ETag before use, so a file read twice is
  downloaded once.
- **Dirty file**: a file open in the mount whose written data is not saved to the server
  yet. Example: after `write()` and before `close()`. After `close()` a new file's save, a save left to the last
  release, or a save whose close wait failed may still wait in the group commit queue.
- **External key**: an optional stable key a client gives a file, unique in the tenant, so
  it can find the file again whatever its path.
- **Folder prefetch**: the mount's listing of a folder after the second lookup miss in it
  within 1 s. For 1 s from when it was asked for, lookups in that folder answer from it.
- **Group commit**: the mount's way of saving: saves and deletes wait in a queue for up to
  `group_commit_window_ms` (10 ms by default) and go to the server together, as one batch.
- **Immediate-claim list**: the mount's list of name patterns (default `*.lock`) whose exclusive
  create claims the name on the server at once, so lock files stay exclusive across machines.
  Other exclusive creates are checked when their first save reaches the server.
- **Implicit folder**: a folder that exists only because something is stored under it. It
  has no row of its own and disappears when its last entry goes.
- **Inline content**: any file, text or binary, whose body ends within the tenant's inline
  limit (256 KB by default), stored directly in Postgres instead of as a blob, by the upload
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
- **Mount**: the `mindmount mount` command, and the folder it serves. It shows a tenant's
  files (or one subtree) as an ordinary Linux folder, so any program can read and write
  them. It runs only on Linux, through FUSE.
- **Node**: one stored entry: a file, a link or an anchor. Implicit folders are not nodes.
- **Open mode**: the server setting `auth.mode = "none"`, for local development only. The
  caller comes from `x-mindmount-*` headers instead of a JWT; with no headers the request
  runs as root (an admin that ACLs do not limit).
- **Paths (token paths)**: an optional list of path prefixes in the token. The caller can
  reach nothing outside them, not even through a link, and admins are limited too.
- **Read rule**: how the server finds a file's bytes: `content_bytes` if set, else the
  blob, else `content_text`. So `content_text` is the file's content only when the other
  two are empty; otherwise it is searchable text only.
- **Restore**: making an old snapshot of a file its current content again, as a new
  version. It needs read access to the snapshot and write access at the destination.
- **Retention**: how long snapshots are kept, a tenant setting: keep snapshots for N days,
  and always keep the last M of each file. A background job removes the rest.
- **Save**: the mount sending a file's written data to the server. It happens on `close`
  and `fsync`; a file only created or truncated is saved when its last descriptor is
  released. `close` of an edited file waits for its save; a new file's save may wait in the group commit
  queue for a few milliseconds after `close` returns.
  A save succeeds only if the file is still the version the mount last saw.
- **Searchable text**: the text server grep searches for a file, kept in the file's
  `content_text` column. Today it is the content of a small text file; later it will also
  be text extracted from a binary document (a docx turned into markdown). By the read rule
  it is served as the file's content only when the file has neither `content_bytes` nor a
  blob.
- **Snapshot**: a stored copy of a file's content at one change. Snapshots are taken only
  under anchors whose snapshot setting is on, and they are what `/v1/versions` lists and
  `restore` uses.
- **Status folder**: the read-only virtual folder `/.mindmount/` at the mount root. Its
  `status` file reports the mount's health and its `errors` file lists recent problems,
  such as saves that failed.
- **Sweep**: a background job that removes stored data nothing uses any more. The
  unreferenced-blob sweep removes blobs no file or snapshot uses; the orphan-object sweep
  removes S3 objects left by uploads that never finished saving.
- **Tenant settings**: per-tenant options set by an admin through `/v1/tenant/settings`,
  such as the inline limit and snapshot retention.
- **Upload rule**: where a written body is stored. A body that ends within the tenant's
  inline limit is stored in Postgres: UTF-8 without NUL in `content_text`, anything else in
  `content_bytes`. A larger body goes to S3 as a blob. Restore applies it again to a
  snapshot's bytes.
- **Version**: a file's state after one change. The version number goes up on every write,
  edit or metadata change of the file, and the ETag names it. Example: a conditional save
  with `If-Match` on version 3 fails if someone already wrote version 4.
