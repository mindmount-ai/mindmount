# Glossary

The words this project uses, in plain terms. Issues, specs and PRs use these terms or plain
English. A new term is added here first.

- **ACL (access control list)**: the list of who may read or write under a path. Each entry
  names a user, a group or the whole tenant, with read or read+write. Example: `group:team_mgmt
  read+write` on `/reports`.
- **ACL carrier (carrier)**: a file or anchor that has its own ACL. Every other file and
  folder uses the ACL of its nearest carrier above it; a carrier with no entries is open to
  admins only. The root `/` is always a carrier.
- **Actor**: who made a change, as recorded in the audit log. It is the principal of the
  request that made it.
- **Admin**: a caller whose token has the `fs:admin` scope. Admins manage links, anchors,
  ACLs, snapshot settings and tenant settings, and are not limited by ACLs, but are still
  limited by the token's paths.
- **Advisory lock**: a Postgres lock on a number the server chooses rather than on a row.
  The server uses them as path locks and as the leader lock (see **Lock**).
- **Anchor**: a stored folder row. Folders are normally implicit; an anchor exists only
  where a folder needs to carry an ACL or a snapshot setting, or to be a link target.
- **Audit log**: the record of every change, one row per affected file or folder, with the
  actor, the time and the paths. It is read with `/v1/changes` and is never edited.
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
  yet. Example: after `write()` and before `close()`.
- **ETag**: the tag the server sends with a file that names its exact version. A client
  sends it back in `If-Match` to say "only if the file is still this version".
- **External key**: an optional stable key a client gives a file, unique in the tenant, so
  it can find the file again whatever its path.
- **FUSE**: the Linux feature that lets an ordinary program serve a file system. The mount
  uses it so that the kernel sends every file operation under the mount point to mindmount.
- **Group**: a name in the token's `groups` claim. An ACL entry for a group applies to every
  principal whose token lists that group. mindmount stores no groups of its own.
- **Idempotency key**: a UUID a client sends with a write (`Idempotency-Key` header). If the
  answer is lost and the client retries with the same key, the server returns the first
  result instead of doing the write twice. Keys are kept 24 hours by default.
- **Implicit folder**: a folder that exists only because something is stored under it. It
  has no row of its own and disappears when its last entry goes.
- **Inline content**: a small text file stored directly in Postgres instead of as a blob.
  Valid UTF-8 up to the tenant's inline limit (256 KB by default) is stored inline.
- **JWT (JSON Web Token)**: the signed token a client sends in `Authorization: Bearer`. It
  carries the tenant, the principal (`sub`), groups, scopes and paths. mindmount checks its
  signature and trusts its claims; it stores no users.
- **Leader lock**: the advisory lock that picks which server instance runs the background
  jobs. Only the instance holding it runs sweeps and snapshot retention.
- **Link**: an entry that points at a file or anchor elsewhere in the tenant. Access is
  checked on the target, and search follows it only if it was made with `traverse: true`.
  The mount shows links as symlinks.
- **Lock**: mindmount has three kinds, all short-lived; it has no leases and no locks a
  client holds across requests.
  - **Path lock**: each write takes a Postgres advisory lock on its path (exclusive) and on
    every folder above it (shared) for the length of its transaction, so writes, moves and
    ACL changes on the same paths happen one after another.
  - **Leader lock**: see above.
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
- **Principal**: the user or agent a request acts for, from the token's `sub` claim. ACL
  entries of type `user` name a principal.
- **Restore**: making an old snapshot of a file its current content again, as a new
  version. It needs read access to the snapshot and write access at the destination.
- **Retention**: how long snapshots are kept, a tenant setting: keep snapshots for N days,
  and always keep the last M of each file. A background job removes the rest.
- **RLS (row-level security)**: a Postgres feature that hides every row whose tenant is not
  the request's tenant, as a second guard after the server's own checks. It applies because
  the server connects as a role that does not own the tables.
- **Round trip**: one request from a client (such as the mount) to the server and its
  answer, or from the server to Postgres. Fewer round trips make an operation faster.
- **S3 object**: one stored item in S3 storage. Each blob is one S3 object, under the
  tenant's prefix (`tenants/<tenant id>/blobs/<random id>`).
- **S3 storage**: any storage service that speaks the Amazon S3 protocol, such as Amazon S3
  or RustFS (used by the tests and the local Docker stacks). Blobs live there.
- **Save**: the mount sending a file's written data to the server. It happens on `close`
  and `fsync`; a file only created or truncated is saved when its last descriptor is
  released. A save succeeds only if the file is still the version the mount last saw.
- **Scope**: what kind of operations a token allows: `fs:read`, `fs:write` and `fs:admin`.
  A scope never widens the ACL: a request needs both the scope and ACL access.
- **Snapshot**: a stored copy of a file's content at one change. Snapshots are taken only
  under anchors whose snapshot setting is on, and they are what `/v1/versions` lists and
  `restore` uses.
- **Status folder**: the read-only virtual folder `/.mindmount/` at the mount root. Its
  `status` file reports the mount's health and its `errors` file lists recent problems,
  such as saves that failed.
- **Sweep**: a background job that removes stored data nothing uses any more. The
  unreferenced-blob sweep removes blobs no file or snapshot uses; the orphan-object sweep
  removes S3 objects left by uploads that never finished saving.
- **Tenant**: one customer's separate space. Its files, users and settings are never
  visible to another tenant. The token names the tenant; the first request for a new tenant
  creates it.
- **Tenant settings**: per-tenant options set by an admin through `/v1/tenant/settings`,
  such as the inline limit and snapshot retention.
- **Token issuer (issuer)**: the outside service that signs JWTs, such as your app's login
  service. The server is configured with each issuer's name, audience and public keys, and
  accepts only tokens they signed.
- **Version**: a file's state after one change. The version number goes up on every write,
  edit or metadata change of the file, and the ETag names it. Example: a conditional save
  with `If-Match` on version 3 fails if someone already wrote version 4.
