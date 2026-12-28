# mindmount Server v1 — Design

**Date:** 2026-10-23
**Branch:** `worktree-mindmount` (from `main`)
**Status:** Draft — awaiting review
**Related:** spec 3 (FUSE mount, `mindmount mount`) follows in the same branch. Integrating a
specific agent platform is a later, separate project.

## Problem

Agents work on files: they read, edit, write, list, glob, grep, and run scripts over
them. A typical agent platform keeps agent files in a Postgres-backed virtual file
system inside its own backend. Such a store grows several limits:

- **No folder links.** A conversation folder cannot appear under each member's
  personal folder.
- **No real permission model.** Access is prefix lists in code; there are no per-folder
  or per-file grants, and no groups.
- **No history.** There is no record of who changed what, and no way to read an old
  version.
- **Not reachable from the sandbox.** Code running in the agent sandbox cannot open VFS
  files; the agent copies each file in and out by hand.
- **Many writers.** Several backend paths write the VFS tables directly, bypassing the
  access layer.

`mindmount` is a new, standalone, multi-tenant file service. It owns file storage
and enforces every rule behind one HTTP API.

## Goals

- A multi-tenant file service. Tenants are fully isolated from each other.
- Files, implicit folders, and admin-managed links to files and folders.
- Small files, text or binary, stored in Postgres up to a size limit; larger files in
  S3-compatible object storage as a manifest of 4 MiB chunks, each its own object. Chunks are
  shared by reference between a file, its versions, its restores and its copies, never by hash
  and never across tenants.
- Streaming upload and download with bounded server memory, whatever the file size.
- Per-folder and per-file ACLs for users, groups, and the whole tenant, enforced inside
  every query (read, list, tree, glob, grep, history).
- A full audit log of every change in every folder. File history (versions of a file's
  content, readable and restorable) only in folders whose history policy is on.
- Agent-shaped operations: server-side atomic edit, optimistic concurrency with
  version tags, batch read and batch write, glob, grep, tree.
- Standalone: no knowledge of any calling platform, its auth, its backend, or Kubernetes. Usable as an
  open-source project.

## Non-goals

- Migrating data from an existing platform's file store.
- The FUSE mount (spec 3).
- Semantic search, chunking, or embeddings.
- Webhooks or change subscriptions. The audit log's ordered `id` is the future cursor.
- Frontmatter parsing or metadata indexing.
- Grep inside blob-stored files.
- Presigned or resumable (tus) uploads.
- Object storage other than S3-compatible (the `BlobStore` trait allows GCS and Azure later).
- A local-disk blob backend.
- Rate limiting. That belongs to the gateway in front of `mindmount`.
- Permission bits other than a file's executable flag, hard links, extended attributes.

## Architecture

### Repository layout

`apps/mindmount` is a self-contained Cargo workspace. It imports nothing from the rest of
the repository, so it can move to its own repository unchanged.

```
apps/mindmount/
├── crates/
│   ├── mindmount-proto/    # API types, error codes, normalized Path type (shared)
│   ├── mindmount-server/   # axum HTTP server: auth, tenancy, store, ACL, links, blobs, audit, search
│   ├── mindmount-client/   # async Rust client library (streaming up/down, ETags)
│   └── mindmount-cli/      # the `mindmount` binary
├── migrations/            # sqlx migrations, embedded in the binary
├── docker-compose.yml     # postgres + adobe/s3mock + mindmount
└── README.md
```

### The `mindmount` binary

| Subcommand | Purpose |
|---|---|
| `serve` | Run the API server and its background jobs |
| `migrate` | Apply database migrations |
| `keys generate` | Write a development signing key pair |
| `chunks check` | Report chunk objects no file holds and chunks a file holds that are gone (see "The chunks check command") |
| `token mint` | Sign a development JWT (`--tenant --sub --groups --scope --paths --ttl`) |
| `ls`, `cat`, `put`, `mv`, `rm`, `grep`, `glob`, `log` | Thin CLI over `mindmount-client`, for testing and scripts |

`mount` is added by spec 3, behind a cargo feature, on top of `mindmount-client`.

### Dependencies

- **PostgreSQL 17+ built with lz4 (the official images, RDS and Cloud SQL are), no
  extensions.** Runs on RDS, Cloud SQL, or stock Postgres. Suggested:
  `wal_compression = lz4`.
- **S3-compatible object storage** (AWS S3, R2, s3mock), accessed through the `object_store`
  crate behind a `BlobStore` trait.
- **No other services.** No Redis, no queue.

### Server properties

- Stateless; scales horizontally. State lives in Postgres and object storage; the only state
  in memory is the change feed's folder subscriptions, which a mount sends again to whichever
  instance it reconnects to. Several instances may
  share one database and one bucket (see "Background jobs" and "Several instances" in docs/guide/production.md).
- `/health` is liveness. `/ready` answers `200 {"status":"ready"}`, or
  `503 {"status":"shutting_down"}` once shutdown starts; it reads only the shutdown flag. On shutdown
  the instance keeps serving for `shutdown_drain_secs` (default 5) with `/ready` at 503 and
  `Connection: close` on every response, then stops.
- Configured by `mindmount.toml`, overridden by `MINDMOUNT_*` environment variables.
- `tracing` with an OpenTelemetry (OTLP) exporter; Prometheus metrics at `/metrics`, on its own listener (`metrics_listen_addr`).

### Request flow

```
HTTP → auth layer (JWT | open mode) → Caller{tenant, principal, groups, scopes, paths}
     → handler → Resolver (path + links → physical node, ACL carrier, history policy)
     → AccessCheck (ACL ∩ scopes ∩ paths)
     → Store (Postgres transaction, SET LOCAL mindmount.tenant) + BlobStore (S3)
     → AuditLog (+ a version if the subtree's history is on), same transaction
```

A committed change always has its audit row: both are written in the same transaction.

## Identity and authentication

### JWT mode (default, `MINDMOUNT_AUTH__MODE=jwt`)

`mindmount` stores no users. It trusts JWTs signed by configured issuers. This is the same
model as PostgREST, Supabase Storage, Hasura, and the Kubernetes API server.

```toml
[[auth.issuers]]
issuer   = "https://app.example.com"
audience = "mindmount"
jwks_url = "https://app.example.com/.well-known/jwks.json"   # refreshed periodically
# or: public_key_file = "/etc/mindmount/issuer.pub"
```

**Required claims:**

```json
{
  "iss": "https://app.example.com",
  "aud": "mindmount",
  "exp": 1793450000,
  "sub": "user_8f3a",
  "tenant": "tenant_acme",
  "groups": ["team_mgmt"],
  "scope": "fs:read fs:write",
  "paths": ["/conversations/c-123/"]
}
```

`groups` and `paths` are optional.

**Scopes:**

| Scope | Grants |
|---|---|
| `fs:read` | Read operations, subject to the ACL |
| `fs:write` | Write operations, subject to the ACL. Use it together with `fs:read`: writes resolve and check the path first, so a token without `fs:read` gets `not_found` on every path. |
| `fs:history` | The change log and version lists: who, when, what, path, size, hash; no content. Subject to the ACL. |
| `fs:versions` | Old content: `?at=` reads and listings, and restore (with `fs:write`). Implies `fs:history`. |
| `fs:admin` | Manage links, anchors, history policy, purge, ACL entries and tenant settings. Implies `fs:history` and `fs:versions`. Bypasses the ACL, but not the token's `paths` restriction. Tenant settings apply to every path, so they need a token whose `paths` cover `/` (or no `paths`). |

**Validation rules:**

- Signature, `iss`, `aud` and `exp` are required, with 60 s of clock skew allowed. `nbf`,
  when present, is checked with the same skew.
- Allowed algorithms: EdDSA, ES256, RS256. ES256 keys must be on P-256 and come from a JWKS (a key file holds an Ed25519 or RSA key). `none` is always rejected. HS256 is accepted
  only when explicitly configured.
- The `Authorization` scheme is matched ignoring case; a 401 carries `WWW-Authenticate: Bearer`.
- A token longer than 16 KB is a 401 before anything of it is decoded.
- Keys rotate by `kid` through the key set. Revocation relies on short lifetimes
  (5–15 minutes recommended); there is no server-side token state.

### Open mode (`MINDMOUNT_AUTH__MODE=none`)

- **Tenant:** taken from the `X-Mindmount-Tenant` header, or `default` when the header is absent.
- **Caller:** every request runs as **root** (principal and actor `root`): admin scope, no ACL
  checks. No other header is read; tests that need a named user use signed tokens.
- **Safety:** the server logs a prominent warning at startup, and `/health` reports `auth_mode: none`.

Both modes produce the same `Caller`. Nothing past the auth layer knows which mode is on.

### Tenants

Tenant IDs in tokens are opaque strings. The first valid request for an unknown tenant
creates it. Creating a tenant also creates its root anchor `/` with the ACL entry
`tenant:* read+write`. Integrators tighten it through the admin API.

## Data model

`tenants` is a small lookup table with no row-level security; the server maps the token's
tenant to its UUID before it sets `mindmount.tenant`. All other tables are
`PARTITION BY HASH (tenant_id)` with 32 partitions, and every
index leads with `tenant_id`. Row-level security filters on
`tenant_id = current_setting('mindmount.tenant')::uuid`. The server connects as a role
that does not own the tables, so row-level security applies to it.

### `tenants`

```sql
CREATE TABLE tenants (
    id           UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    external_id  TEXT NOT NULL UNIQUE,
    settings     JSONB NOT NULL DEFAULT '{}',   -- inline_max_bytes
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
```

### `nodes`

One row per file, link, or anchor. Folders are implicit: a folder exists while a path
under it exists. Explicit `dir` rows, called **anchors**, exist only to carry ACL
entries, a history policy, or to be link targets.

```sql
CREATE TABLE nodes (
    tenant_id      UUID NOT NULL,
    id             UUID NOT NULL DEFAULT gen_random_uuid(),
    path           TEXT COLLATE "C" NOT NULL,
    name           TEXT COLLATE "C" GENERATED ALWAYS AS (substring(path FROM '[^/]*$')) STORED,
    kind           TEXT NOT NULL CHECK (kind IN ('file', 'link', 'dir')),
    target_id      UUID,              -- link: target node (file or anchor)
    traverse       BOOLEAN,           -- link: followed by tree/glob/grep (NOT NULL for links, default false)
    acl_node_id    UUID NOT NULL,     -- nearest ACL carrier; self if this node is a carrier
    external_key   TEXT,              -- optional client-assigned stable key
    content_text   TEXT COMPRESSION lz4,    -- file: searchable text; the content of a small text file
    content_bytes  BYTEA COMPRESSION lz4,   -- file: original bytes of a small binary file
    chunk_ids      UUID[],            -- file over the inline limit: its chunk ids in order, with content_blocks its manifest
    content_blocks BYTEA,             -- file in S3: its block hashes, 32 bytes per chunk
    moved_in_tags  TEXT[],            -- file: the tags of files moved over it (see "Version tags")
    moved_in_version BIGINT,          -- the version at which they count
    content_hash   BYTEA,             -- file: the content hash, inline or in S3
    size_bytes     BIGINT,            -- file: exact byte size
    media_type     TEXT,
    version        BIGINT NOT NULL DEFAULT 1,
    history_change_id BIGINT,         -- file: its newest version (a change id), or NULL
    history        BOOLEAN,           -- anchor: history policy for the subtree; NULL = inherit
    history_window_days INTEGER,      -- anchor, history on: 1 to 365
    history_since  TIMESTAMPTZ,       -- anchor: when history last turned on under it
    history_until  TIMESTAMPTZ,       -- anchor: when history last turned off under it
    metadata       JSONB NOT NULL DEFAULT '{}',   -- opaque to mindmount
    executable     BOOLEAN NOT NULL DEFAULT false, -- a file's; no part of its version
    created_by     TEXT NOT NULL,
    modified_by    TEXT NOT NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    modified_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, id),
    FOREIGN KEY (tenant_id, target_id)   REFERENCES nodes (tenant_id, id) ON DELETE CASCADE,
    FOREIGN KEY (tenant_id, acl_node_id) REFERENCES nodes (tenant_id, id),
    CONSTRAINT nodes_file_shape CHECK (kind <> 'file' OR (target_id IS NULL AND traverse IS NULL
           AND history IS NULL AND content_hash IS NOT NULL AND size_bytes IS NOT NULL)),
    CONSTRAINT nodes_link_shape CHECK (kind <> 'link' OR (target_id IS NOT NULL
           AND traverse IS NOT NULL AND history IS NULL)),
    CONSTRAINT nodes_dir_shape CHECK (kind <> 'dir' OR (target_id IS NULL AND traverse IS NULL)),
    CONSTRAINT nodes_file_has_content CHECK (kind <> 'file'
           OR (num_nonnulls(content_bytes, chunk_ids) <= 1
               AND num_nonnulls(content_text, content_bytes, chunk_ids) >= 1)),
    -- the one check text extraction drops, to keep extracted text beside the original bytes
    CONSTRAINT nodes_file_text_is_alone CHECK (kind <> 'file' OR content_text IS NULL
           OR num_nonnulls(content_bytes, chunk_ids) = 0),
    -- text that is the content has the file's size, so extracted text cannot pose as content
    CONSTRAINT nodes_text_content_matches_size CHECK (kind <> 'file'
           OR content_bytes IS NOT NULL OR chunk_ids IS NOT NULL
           OR octet_length(content_text) = size_bytes),
    CONSTRAINT nodes_link_has_no_content CHECK (kind <> 'link'
           OR num_nonnulls(content_text, content_bytes, chunk_ids) = 0),
    CONSTRAINT nodes_dir_has_no_content CHECK (kind <> 'dir'
           OR num_nonnulls(content_text, content_bytes, chunk_ids) = 0)
) PARTITION BY HASH (tenant_id);

CREATE UNIQUE INDEX ON nodes (tenant_id, path)
    INCLUDE (acl_node_id, kind, size_bytes, modified_at, version);   -- stat answered from the index
CREATE INDEX ON nodes (tenant_id, path) WHERE kind = 'link';
CREATE INDEX ON nodes (tenant_id, name, path);                       -- basename glob
CREATE INDEX ON nodes (tenant_id, target_id) WHERE target_id IS NOT NULL;
CREATE UNIQUE INDEX ON nodes (tenant_id, external_key) WHERE external_key IS NOT NULL;
CREATE INDEX nodes_chunk_ids ON nodes USING gin (chunk_ids) WITH (fastupdate = off);
```

`history` is also constrained: `history IS NOT TRUE` or the window is 1 to 365 and `history_since`
is set. `nodes_chunk_ids` is a GIN index, which the unused-chunk check (see "Content storage")
probes once per chunk id to find the rows that hold it. A chunk id can be held by a node and any
number of versions, and by more than one node after a restore to another path or a copy.
`fastupdate` is off: with it on, every probe scans the partition's whole pending list, and a
check of 1,000 ids for a large tenant took about 1.4 s against about 6-8 ms.

**Read rule.** A file's bytes are `content_bytes` if set, else the chunks named by `chunk_ids`
if set, else `content_text`. `content_text` is the file's searchable text: today the content of
a small text file, later also text extracted from a binary document. It is the content only
when `content_bytes` and `chunk_ids` are both `NULL`, and the checks
`nodes_file_has_content` and `nodes_text_content_matches_size` keep it so.

**Manifest.** The `chunk_ids` of a file over the inline limit, with its `content_blocks`, are
its manifest: chunk i holds bytes `i × 4 MiB` up to `(i + 1) × 4 MiB` (the last chunk may be
shorter), and chunk i's object is `{prefix}/tenants/{tenant}/chunks/{chunk id}`. A chunk id is a
random UUID v4, never reused, and a chunk's object never changes. The manifest has at least one
chunk and no `NULL` id (`nodes_chunk_ids_are_ids`). Every file over the inline limit is a
manifest, even with one chunk; there is no other way to store it. A manifest is not in the
node, stat, listing, feed or version-list columns: 4 KiB per GiB in every row would cost every
listing. Reads, writes, copies and `at` reads load it with their own primary-key query in the
same transaction.

**Content hash.** `content_hash` is the Dropbox content hash: the SHA-256 of each 4 MiB block,
then the SHA-256 of those digests in order (32 bytes; lowercase hex in the API). It is not the
`sha256sum` of the file. Content in S3 keeps its block hashes in `content_blocks`, next to
`chunk_ids` (both set or both `NULL`, and `32 × cardinality(chunk_ids)` bytes long, which is
`32 × ⌈size / 4 MiB⌉` by the size check): one hash per chunk, so a delta write rehashes only the blocks it
touches. Every row that copies a manifest (a version, a merge, a baseline, a restore, a copy, a
move) copies `chunk_ids` and `content_blocks` together. Inline content keeps none: its hash is
computed from its bytes.

There is deliberately no `(tenant_id, acl_node_id)` index. The VFS benchmarks showed it
leads the planner into slow plans.

### `versions` and `folder_versions`

A **version** is a stored state of a file in its history. Only files in a folder whose history
is on get versions (see "History policy" and "Versions on the write path").

```sql
CREATE TABLE versions (
    tenant_id       UUID NOT NULL,
    change_id       BIGINT NOT NULL,        -- the change that started it; never changes
    node_id         UUID NOT NULL,          -- not a foreign key: versions outlive nodes
    path            TEXT COLLATE "C" NOT NULL,   -- the start change's path; never changes
    parent_path     TEXT COLLATE "C" NOT NULL,   -- the folder that path is in
    kind            TEXT NOT NULL CHECK (kind IN ('save', 'create', 'restore', 'move',
                                                  'delete', 'baseline')),
    content         BYTEA COMPRESSION lz4,  -- its own copy of the inline bytes
    chunk_ids       UUID[],                 -- its manifest, shared with the node and other versions
    content_blocks  BYTEA,                  -- the block hashes of those chunks, with the ids
    content_hash    BYTEA,                  -- after merges; NULL on a delete version
    size_bytes      BIGINT,
    window_days     INTEGER NOT NULL,       -- copied from the policy when it is made
    policy_node_id  UUID NOT NULL,          -- the anchor whose policy made it
    updated_at      TIMESTAMPTZ NOT NULL,   -- its last merged save
    superseded_by   BIGINT,                 -- the change that ended its state
    expires_at      TIMESTAMPTZ,            -- that change's time + window_days
    PRIMARY KEY (tenant_id, change_id)
) PARTITION BY HASH (tenant_id);
CREATE INDEX versions_node ON versions (tenant_id, node_id, change_id DESC);
CREATE INDEX versions_path ON versions (tenant_id, path, change_id DESC);
CREATE INDEX versions_parent ON versions (tenant_id, parent_path, path, change_id DESC);
CREATE INDEX versions_policy ON versions (tenant_id, policy_node_id);
CREATE INDEX versions_expiry ON versions (tenant_id, expires_at) WHERE expires_at IS NOT NULL;
CREATE INDEX versions_chunk_ids ON versions USING gin (chunk_ids) WITH (fastupdate = off);
```

Constraints (`migrations/0001_init.sql`): `content` and `chunk_ids` are never both set; a delete version has
none of `content`, `chunk_ids` and `content_hash`; every other version has one of `content` and
`chunk_ids`; `superseded_by` and `expires_at` are both set or both null. A version's op, principal, actor, carrier and start time are those of its `changes` row; `changes` is
never pruned, so the join always finds it.

`folder_versions` records when a folder existed while its parent's history was on, so a
point-in-time view of a folder reads only its direct children. Columns: `path`, `parent_path`,
`change_id` (the first entry under it), `superseded_by` and `expires_at` (the last entry left),
`ended_carrier` (the folder's own carrier when it ended), `window_days`, `policy_node_id`;
primary key `(tenant_id, change_id, path)`. Folders stay implicit; these rows hold no content.

### `object_uploads` and `object_deletes`

- `object_uploads (tenant_id, chunk_id, started_at, heartbeat_at)`: a **pending upload**, one
  row per chunk id an in-flight request may still store. Primary key `(tenant_id, chunk_id)`.
- `object_deletes (tenant_id, chunk_id, queued_at, attempts, next_attempt_at)`: the **delete
  queue**: chunk ids whose object is to be deleted, once `next_attempt_at` passes and a check
  finds that no row holds the id. Primary key `(tenant_id, chunk_id)`.

A chunk object under the tenant prefix is at any moment held by a manifest (`nodes` or
`versions`), a pending upload, or the delete queue, or already deleted; each move between them
is one transaction. The delete queue is not exclusive: a remover queues the ids that leave its
row even when another row still holds them, and the worker drops the row of an id still held.
"Content storage" defines how ids move between them.

### `acl_entries`

```sql
CREATE TABLE acl_entries (
    tenant_id       UUID NOT NULL,
    acl_node_id     UUID NOT NULL,
    principal_type  TEXT NOT NULL CHECK (principal_type IN ('user', 'group', 'tenant')),
    principal_id    TEXT NOT NULL,          -- '*' when principal_type = 'tenant'
    can_read        BOOLEAN NOT NULL,
    can_write       BOOLEAN NOT NULL CHECK (can_read OR NOT can_write),
    granted_by      TEXT NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, acl_node_id, principal_type, principal_id),
    FOREIGN KEY (tenant_id, acl_node_id) REFERENCES nodes (tenant_id, id) ON DELETE CASCADE
) PARTITION BY HASH (tenant_id);

CREATE INDEX ON acl_entries (tenant_id, principal_type, principal_id, acl_node_id);
```

### `changes` (audit log)

One row per affected node, for every change, in every folder.

```sql
CREATE TABLE changes (
    tenant_id      UUID NOT NULL,
    id             BIGINT GENERATED ALWAYS AS IDENTITY,
    operation_id   UUID NOT NULL,      -- groups rows of one request (e.g. a folder move)
    node_id        UUID NOT NULL,
    op             TEXT NOT NULL CHECK (op IN ('create','write','edit','move','delete',
                                               'link','unlink','acl','policy','restore',
                                               'metadata','purge')),
    path           TEXT COLLATE "C" NOT NULL,
    old_path       TEXT COLLATE "C",
    acl_node_id     UUID NOT NULL,     -- carrier of `path` at the time of the change
    old_acl_node_id UUID,              -- move: carrier of `old_path` before the move; acl: the previous carrier
    content_hash   BYTEA,
    size_bytes     BIGINT,
    principal      TEXT NOT NULL,      -- the token's sub
    actor          TEXT NOT NULL,      -- the token's act.sub, else the principal
    context        JSONB,              -- an operation's own fields
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    xid            XID8 NOT NULL DEFAULT pg_current_xact_id(),   -- 0010: the change feed's cursor
    PRIMARY KEY (tenant_id, id)
) PARTITION BY HASH (tenant_id);

CREATE INDEX ON changes (tenant_id, path, id DESC);
CREATE INDEX ON changes (tenant_id, old_path, id DESC) WHERE old_path IS NOT NULL;
CREATE INDEX ON changes (tenant_id, node_id, id DESC);
CREATE INDEX changes_created ON changes (tenant_id, created_at, id);   -- `at=<time>` in one probe
CREATE INDEX changes_xid ON changes (xid);                     -- the feed check, all tenants
CREATE INDEX changes_tenant_xid ON changes (tenant_id, xid);   -- a feed catch-up, one tenant
```

`xid` is the top-level transaction that wrote the row, so every row of one transaction has the
same value, savepoints included. The change feed reads by it, as PgQ does: the rows that became
visible between two snapshots (`pg_snapshot`) are those whose `xid` is at or above the first
snapshot's xmax, or was in progress at it. A long transaction that commits late is read once,
by the first check that sees it committed; change ids, taken at insert, cannot do that. Both
indexes are partitioned (one per hash partition). `changes_xid` serves the check across
tenants; `changes_tenant_xid` serves a catch-up, which through `changes_xid` would count other
tenants' rows against its rows-read limit.

`operation_id` is for display only. Every row stands alone, so a future undo never
depends on grouping. TigerFS (ADR-017) dropped batch grouping for exactly this reason.

The recorded carriers are not foreign keys: history outlives the nodes and anchors it
describes. "History access" defines how they are used.

### The change feed's functions

Migration `0010_change_feed.sql` adds three functions. Each holds no business rule, only
reads, and the feed's check task is their one caller.

- **`mindmount_feed_rows(since pg_snapshot, max_rows bigint)`**, `SECURITY DEFINER`: a definer
  function for the feed check; it reads `changes` only and returns seven routing columns
  (`tenant_id`, `op`, `path`, `old_path`, `node_id`, `acl_node_id`, `old_acl_node_id`) of the
  rows of every tenant that became visible since `since`, and reads nothing else: no `nodes`,
  no content, no actor, no context. Owned by the migration role, which owns the tables and so
  skips row-level security that is not forced; the app role is separate (`RoleIsolation`).
  Static PL/pgSQL: no SQL is built from text. `STRICT` (a `NULL` limit reads nothing).
  `search_path = pg_catalog, pg_temp` and every name schema-qualified. Two statements, each
  reading at most `max_rows`: the new range, and, only when the snapshot had transactions in
  progress, one lookup per such transaction. Each runs as a generic plan
  (`plan_cache_mode = force_generic_plan`), with `jit = off`, `enable_seqscan = off` and no
  parallel workers; the migration's comments give the measured reason for each.
- **`mindmount_feed_nodes(tenants text[])`**: per tenant, the facts of the rows' nodes (the
  carrier now, whether it is a link). Called only for tenants with subscriptions on the
  instance and rows in the check.
- **`mindmount_feed_groups(groups text[])`**: per (tenant, caller) group, its readable carriers
  and the stat of its paths, the statements the per-tenant routes run, in one round trip. A
  group whose statements fail answers one `failed` row with the error's SQLSTATE, and the
  other groups are read as usual.

The last two run with the caller's rights (not `SECURITY DEFINER`): for each tenant they set
`mindmount.tenant` transaction-locally, as a tenant transaction does, read under row-level
security, and put back the setting they found. `search_path = public, pg_catalog, pg_temp`.
`EXECUTE` on all three is revoked from `PUBLIC` and granted to `mindmount_app` only.

**Security posture.** The app role can already set any tenant, so SQL injection under it can
already read every tenant's data; `mindmount_feed_rows` adds the routing columns of recent
changes to what such an attacker sees, nothing beyond. Row-level security guards against bugs
in the application's logic, and the feed does not weaken that: a line's content and its access
filter run under the subscriber's row-level security, so a routing bug gives at most a spurious
line about the subscriber's own path. The two caller's-rights functions have the same rights as
today's per-tenant calls and open no new way past row-level security. The change feed spec
(`2026-11-16-change-feed.md`, "Reading across tenants") weighs the alternatives.

### Invariants

The service enforces these in code, under the write locks described in "Writes", and
tests cover each one:

1. No link targets another link. Creating a link to a link resolves to the final target.
2. No file is an ancestor of another node.
3. A link cannot target one of its own ancestors.
4. Creating or removing links and anchors, and changing ACL entries or history policy,
   require `fs:admin`. A writer may still move or delete a folder that contains links or
   anchors when it can write every carrier in it: those operations never widen access,
   because a link grants nothing beyond its target's ACL and a moved carrier keeps its
   entries. Moving or deleting a file or folder that has, or contains one that has, its own ACL also
   needs write access on the carrier that governs its parent, so write access to it is not enough
   to take away what an admin set up.
5. Every file has exactly one of inline content (`content_text` or `content_bytes`) or a
   manifest (`chunk_ids`), plus `content_hash` and `size_bytes`.
6. Every node's `acl_node_id` is its nearest carrier: itself if it is a carrier, otherwise
   the deepest carrier among its ancestors. Creation, moves, and ACL changes keep this
   true (see "Writes", "Move", "ACL changes").
7. The content invariant: every version inside its window (a delete version excepted) and every
   live file has its content, inline bytes or a manifest whose chunk objects all exist. A chunk
   object is deleted only after a check finds that no node and no version holds its id (see
   "Content storage"). Versions share chunks with the live file and with each other by
   reference, so a chunk lives until the last row that holds it is gone, and versions can still
   be removed in any order.
8. Every live file in a folder whose history is on has a version that is not ended, and
   `nodes.history_change_id` names it (see "Versions on the write path").

## API

All endpoints are under `/v1`. The tenant always comes from the caller, never from the URL.

### Conventions

- **Paths:**
  - Absolute and normalized. Not allowed: `.` or `..`, empty segments, NUL bytes, or a
    trailing slash on a file.
  - Each segment is at most 255 bytes; the whole path at most 4,096 bytes and 128 segments
    (`invalid_path`). A move or a link that would make a path past either limit is refused.
  - In URLs, each segment is percent-encoded UTF-8 and the server decodes exactly once,
    from the raw request URI. An encoded `/` (`%2F`) inside a segment is `invalid_path`.
    The client library and CLI encode automatically.
- **Version tags:**
  - `ETag: "{node_id}:{version}"` on every file response. A read at a moment (`?at=`) answers
    `"{node_id}:c{change_id}:{first 8 hex of content_hash}"`: a merge into the version
    changes it.
  - Writes accept `If-Match` (reject if the file changed since it was read) or
    `If-None-Match: *` (create only), never both; any other `If-None-Match` is `400`.
  - Reads accept `If-None-Match` with one tag, a list, weak tags or `*`, and return `304` when
    any names the current version.
  - After a file is moved over another, the moved file's last tag names the replaced file's
    content too, until that file's next write. Every place that takes a tag accepts it
    (`nodes.moved_in_tags`, counted only while `version` is `moved_in_version`; at most 8 tags,
    for a chain of moves). Answers always carry the file's own tag.
- **Request headers:**
  - `X-Mindmount-Metadata`: base64 of UTF-8 JSON, at most 4 KB. Stored in `nodes.metadata`.
    Larger metadata goes through `PATCH /v1/metadata`.
  - `X-Mindmount-External-Key`: optional; sets `nodes.external_key`.
- **Errors:** JSON `{ "code", "message", "path", "request_id" }` (see "Errors").
- **OpenAPI** is generated with `utoipa` and served at `/v1/openapi.json`. `/health` and `/ready` sit
  outside `/v1`; `/metrics` is served on its own listener (`metrics_listen_addr`), not on the API
  port.

### Files (`fs:read`, `fs:write`)

| Endpoint | Behaviour |
|---|---|
| `GET /v1/files/{*path}` | Stream the content. Supports `Range`. `?at=<change id or RFC 3339 time>` reads the file that was at the path at that moment (`fs:versions`; `404` when no version answers). `?manifest` answers `200` with the file's manifest as JSON instead of its bytes (see "Manifests and reads"); it honours `If-Match` and `at` as a read does, and a file within the inline limit answers an empty chunk list with its size. Every file streams through the server, whatever its storage: there is no redirect to object storage. |
| `HEAD /v1/files/{*path}` | Metadata in headers only. |
| `PUT /v1/files/{*path}` | The raw request body is the file content (not form-encoded). `Content-Type` sets `media_type`. Optional `Content-Length` (early `too_large`) and `x-mindmount-content-hash` (the expected content hash, 64 lowercase hex; a mismatch is `422 content_mismatch` and nothing is stored). Returns metadata, including `content_hash`, and the new ETag; with `?manifest`, the same JSON plus a `manifest` field (the format of `GET ?manifest`). With `x-mindmount-copy-source: <path>` (percent-encoded, with its leading `/`) and no body, it copies that file by reference instead (see "Copies"). A retry under one `Idempotency-Key` must send the same flags: a replay returns the first answer as it was given, so a retry that adds `?manifest` gets an answer without a manifest. |
| `PATCH /v1/files/{*path}` | A delta write: the body is a librsync delta against the version `If-Match` names (required; `If-None-Match` is refused). Optional `x-mindmount-content-hash` as on `PUT`. Answers as `PUT`, `?manifest` included (see "Delta writes"). |
| `DELETE /v1/files/{*path}` | Delete one file. Accepts `If-Match`. |
| `POST /v1/edit` | `{path, old, new, replace_all, if_version}`: atomic replacement on the server. |
| `POST /v1/move` | `{from, to, overwrite}` for a file or a whole folder. Answers `too_large` when the subtree has more than `limits.max_subtree_nodes` nodes. |
| `POST /v1/delete-folder` | `{path}`: delete every node under the path. All or nothing. Answers `too_large` when the subtree has more than `limits.max_subtree_nodes` nodes. |
| `PATCH /v1/metadata` | `{path, metadata, if_version}`: replace `nodes.metadata` of the file at `path`, following links like a write. Bumps the version and writes a `metadata` audit row. |
| `PATCH /v1/executable` | `{path, executable, node_id?}`: set whether the file at `path` is executable, following links like a write. The version and the ETag stay. Writes a `metadata` audit row when the flag changes; `412` when the path holds another file than `node_id`. A `PUT` (`X-Mindmount-Executable`), a batch put and a move over a file (`executable`) can set it too (`2026-12-27-executable-files.md`). |
| `GET /v1/stat?path=&at=` | JSON metadata: kind, size, media type, version, `created_*`/`modified_*`, `can_write`, `acl_id`, link target and `traverse`. When the last segment is a link, it describes the link itself (like `lstat`); stat the target path for the target. Without `at`, a path with no link on it costs one statement (lookup and access together) in one short transaction; a path with a link resolves hop by hop. With `at` (`fs:versions`): the entry as it was (path, size, hash, the version's start change, `updated_at`, principal, actor, op). |
| `GET /v1/list?path=&at=&cursor=&limit=` | Folder children with full metadata, one level, sorted by name, cursor-paged. With `at` (`fs:versions`): the point-in-time view of the folder, its direct files and folders as they were (see "History access"). |
| `POST /v1/read-batch` | `{paths[]}` or `{prefix, max_bytes}`: streams newline-delimited JSON of `{path, meta, content}`. Only text carries `content`: binary files and files stored in S3 return metadata only. A folder among `paths` gives that item `is_a_directory`. The budget counts each line's serialized size (content, path and a fixed per-entry overhead), and prefix mode also stops at the batch path limit; either ends the response with `complete: false`. |
| `POST /v1/batch` | `multipart/form-data`: a first part `items`, `{items: [{op: put, path, body, if_match, if_none_match, key, media_type, metadata, external_key} or {op: delete, path, if_match, key}]}`, then one `application/octet-stream` part per put, named as its item's `body`. One transaction for up to 1,000 items and 64 MiB of put bodies. Answers 200 with one result per item, in order, each what the single-file route would answer, and the tenant's `inline_max_bytes`. A put body over the inline limit is that item's `too_large`. Each item makes versions as a single save or delete does. |
| `POST /v1/lookup` | `{node_ids[]}` or `{external_keys[]}`: paths and metadata for the nodes the caller can read. |

### Search (`fs:read`)

| Endpoint | Behaviour |
|---|---|
| `GET /v1/tree?path=&depth=&per_dir=&limit=` | Tree view. Defaults: depth 3, 20 entries per folder plus a "more" marker, 500 total. |
| `POST /v1/glob` | `{path, pattern, limit}`: sorted virtual paths. |
| `POST /v1/grep` | `{path, pattern, fixed, case_insensitive, include_glob, output: files\|lines\|count, context_lines, limit}`: streamed results with a final summary (`complete`, `truncated_reason`, `skipped_files`). |

### History (`fs:history`, `fs:versions`)

Every endpoint here follows "History access". Without `fs:history`, `fs:read` alone shows no
history. A change id or an RFC 3339 timestamp is accepted wherever a moment (`at`) is.

| Endpoint | Behaviour |
|---|---|
| `GET /v1/changes?path=&recursive=&since=&until=&principal=&actor=&op=&cursor=&limit=` | `fs:history`. Audit rows for a file, or a folder and everything under it. Matches `path` and `old_path`, so moves into and out of the folder appear. Newest first. It is the audit log, not old content: `purge` rows are admin-only like `acl` and `policy`. |
| `GET /v1/versions?path=` or `?node_id=` | `fs:history`. One file's versions, newest first, following renames: start change, start time, `updated_at`, principal, actor, op, path then, size, hash, whether it has content. `path` is the file now there; `node_id` reaches a deleted file. Versions of a file whose current access the caller lacks are never returned: by `node_id` the answer is the same as for an unknown id (404). Paged: `limit` (default 100, at most 1000) and `cursor` (versions older than that change id); `next_cursor` continues. |
| `GET /v1/files`, `/v1/stat`, `/v1/list` with `at` | `fs:versions`. See "Files" above. |
| `POST /v1/restore` | `{path, at, to?, overwrite?, if_match? \| if_unchanged_since?}` (`fs:versions` and `fs:write`): writes what was at `path` at `at` back, as new versions (`op = restore`). A file, or a whole folder (see "Restore"). |

### Change feed (`fs:read`)

| Endpoint | Behaviour |
|---|---|
| `GET /v1/feed` | A websocket upgrade (RFC 6455) with the bearer token, for any token that can read (else `403` before the upgrade). `503 unavailable` when the instance is draining or serves `feed.max_connections` feeds. JSON text frames with a `type` field (`mindmount-proto`, module `feed`): the server sends `hello`, `lines`, `confirmed`, `cursor`, `start_over` and `going_away`; the mount sends `subscribe` and `unsubscribe`. See "Change feed" below and the change feed spec (`2026-11-16-change-feed.md`, "The wire"). |

Close codes: 1000 when the mount unmounts; 1001 after `going_away` at a drain or at the
connection's age limit; 1002 for a message from the mount the server cannot parse; 1008 after
`going_away {token}` at the token's `exp`; 1011 (internal error) when a database error stops
the instance answering a subscribe (it cannot read the cursor), or when the connection's
(tenant, caller) group failed three checks in a row; 1013 after `going_away {slow}` when the
connection's send queue is full.

### Admin (`fs:admin`)

| Endpoint | Behaviour |
|---|---|
| `POST /v1/links` | `{path, target, traverse}`: create a file or folder link. Missing folder targets become anchors. |
| `DELETE /v1/links?path=` | Remove a link. The target is unaffected. |
| `PUT /v1/anchors` | `{path, history: "on" \| "off" \| null, window_days?}`: create an anchor, or set its history policy (see "History policy"). `window_days` is 1 to 365 (default 30) and only with `"on"`; `null` inherits. |
| `GET /v1/anchors?path=&cursor=&limit=` | Each anchor at or below `path` with its policy, window, `history_since`, and, for an anchor that made versions, its version count and content bytes in Postgres and in S3 (logical bytes: a chunk that several versions share counts once per version). Paged. |
| `DELETE /v1/anchors?path=` | Remove an anchor. Its ACL entries are removed and its inheriting nodes fall back to the parent's carrier (see "ACL changes"). Rejected while links target it. An anchor that carries a history stamp (`history_since` or `history_until`) is kept as an inherit anchor, so the refusal of folder views before or after its history still finds it; a repeated `DELETE` answers 204 and changes nothing else. |
| `POST /v1/history/purge` | `{path, before?, dry_run?}`: remove versions and ended folder rows at or below `path` that started before `before` (default: all); never the newest version of a file. `dry_run` answers the count and bytes only. See "Purge". |
| `PUT /v1/acl` | `{path, entries[]}`: replace the explicit entries at a path, creating the carrier if needed (see "ACL changes"). A file path makes the file its own carrier. |
| `DELETE /v1/acl?path=` | Stop the path being a carrier: its nodes inherit again. An anchor that has no history policy or stamp and no link pointing at it is removed; one with a history stamp stays as an inherit anchor. |
| `GET /v1/acl?path=` | The explicit and effective entries. |
| `GET /v1/acl/readable-ids` | The caller's readable ACL carrier IDs, for integrators that filter their own derived data. Available with `fs:read`. `all: true` only for an ACL-bypassing token without a `paths` restriction. A restricted token gets only carriers on the way to or inside its prefixes, plus its `paths`, which integrators must also apply. |
| `PUT /v1/tenant/settings` | The inline limit. `GET` and `PUT` answer with an `ETag` (`"settings-<16 hex>"`, from a hash of the settings); a `PUT` with `If-Match` stores only while the settings still have that tag, compared and swapped in one `UPDATE`, `412 version_conflict` otherwise. Without `If-Match` it replaces them. |

## Behaviour

### Path resolution

There is one resolver for every request:

1. One query loads the rows for every ancestor and the path itself:
   `path = ANY(:ancestors_and_self)`.
2. If a link is found on the way down (the first one from the root), the path is rewritten onto the
   link's target and step 1 repeats. After 8 hops the error is `link_loop`.
3. If any ancestor is a file, the error is `not_a_directory`, unless the caller cannot
   read that file, in which case it is `not_found` (no existence leaks).
4. The result is:
   - the virtual path and the physical path;
   - the node, if it exists;
   - the nearest ACL carrier;
   - the nearest anchor with a history policy, when it is on: its node id, window and
     `history_since`.

Usually this is one query of 0.1–0.5 ms, plus one more per link followed.

### Access checks

**Effective access** = ACL ∩ token scopes ∩ the `paths` restriction.

- **ACL:**
  - The nearest carrier decides; explicit entries replace inherited ones.
  - A principal matches by user, by any of its groups, or by `tenant:*`. Grants from
    matching entries combine.
  - A carrier with no entries is admin only.
- **Links are only navigation:**
  - Access is checked on the target.
  - Every link followed on the way must also be readable. This check comes before any
    other rule, including the "something under it is readable" rule for folders, so a
    hidden link is never usable through listing, search or batch reads.
  - A link appears in a listing or tree only if the caller can read both the link and its
    target, and the target's physical path is inside the token's `paths`.
- **`paths`:** both the virtual and the physical path must fall inside one of the allowed
  prefixes, so a link cannot escape the restriction. It applies to `fs:admin` tokens too.
- **No existence leaks:**
  - Without read access the answer is `not_found`.
  - `forbidden` means "readable but not writable", or a missing scope.
  - An implicit folder appears only if the caller can read something under it.

### Streaming uploads

1. **Inline or chunks.** The server reads up to the tenant's inline limit (default 256 KB).
   If the stream ends there, the file is stored in Postgres (compressed by Postgres with
   lz4), whatever its content: valid UTF-8 without a NUL byte in `content_text`, anything
   else in `content_bytes`. Otherwise the buffered prefix and the rest of the stream are cut
   into 4 MiB chunks. Each chunk gets a new chunk id and is registered as a pending upload
   (see "Content storage") before its first byte, then written to S3 with one plain `PUT`.
   Every write sets one of `content_text`, `content_bytes` and `chunk_ids` (with
   `content_blocks`) and clears the others in the same statement.
   Design: `docs/specs/2026-11-12-small-files-in-postgres.md`.
2. **Hash while uploading.** Every body chunk updates the content hash, and each full 4 MiB
   block's hash is that chunk's entry in `content_blocks`. At most
   `limits.upload_chunks_in_flight` (default 4) chunk `PUT`s are in flight at once.
3. **Bounded memory.** About one chunk being filled plus `limits.upload_chunks_in_flight` chunks
   being sent (4 MiB each). A server-wide semaphore caps concurrent large uploads (default
   32); further uploads wait. `max_file_bytes` is checked as bytes arrive.
4. **Complete.** Wait for the last chunk `PUT`, finalize the hashes and check the expected content hash
   if it was sent (on mismatch: refuse with `content_mismatch`).
5. **Adopt the chunks inside the write transaction**, as defined in "Content storage": the
   transaction removes the request's pending upload rows, and fails with `unavailable` if the
   delete worker already queued one. Every chunk of a full upload is new: nothing compares
   blocks with the old content, and identical uploads are not deduplicated.
6. **Failure or disconnect.** A refused or failed write queues its chunk ids (one small
   transaction when the request ends); a pending upload whose heartbeat stopped is moved to
   the queue by the delete worker.

### Content storage

A chunk object in S3 is deleted only through the delete queue, after a check that no row holds
its id. No content is shared by hash, and no sweep deletes by inference. This part works in
every folder, with history on or off.

- **Keys.** Every chunk is a new object `{prefix}/tenants/{tenant}/chunks/{chunk id}`, named by
  an id in a manifest. One chunk id can be held by one node and any number of versions, and by
  more than one node after a restore to another path or a copy. Chunks are shared only by
  reference, by an operation that names its source: a save keeps the ids of the blocks it did
  not touch, a restore reuses its version's manifest, a copy reuses its source's. Nothing
  copies an S3 object.
- **Pending upload.** A new chunk's id is registered in `object_uploads` before its first byte
  goes to S3, in one statement for each batch of chunks (`limits.upload_chunks_in_flight`
  ids) and in its own short transaction, before any locked transaction of the request. One
  task refreshes `heartbeat_at` of all the request's rows every minute, in one statement per
  beat, until the request's write transaction ends. The write transaction that stores the
  chunks runs `DELETE FROM object_uploads ... RETURNING` (**adopt**): too few rows returned
  means the worker already queued an id, and the write fails with `unavailable` (retry). A
  request that ends otherwise removes its rows and queues every id, since a slow upload may
  have created an object after the worker deleted it. The worker moves rows whose heartbeat is
  older than 15 minutes to the queue. Nothing lists the bucket.
- **Overwrite and delete.** Inline content goes with its row. Whatever takes chunk ids out of a
  row (a save replacing the node's manifest, a merge replacing a version's, a delete or move
  over a file, expiry, purge, a folder delete, a batch, a restore that replaces a file)
  queues the ids that leave the row, in one statement at the end of its transaction: an
  `INSERT INTO object_deletes ... ON CONFLICT DO UPDATE`, ids distinct and in id order, so that
  every remover and the worker lock queue rows in one order. A save queues only the ids its
  new manifest lacks. An id another row still holds is queued anyway; the worker drops it. An
  id already queued is due at the later of its time and the new one, so the last drop of an id
  always gets the full grace. No lock is taken and no index is read at drop time. An
  unversioned save of an inline file runs no extra statement.
- **Why queueing without a check is safe.** A chunk id enters a manifest only by copying it
  from a row the transaction holds locked (`FOR SHARE` or `FOR UPDATE`: a save its node, a
  restore its source version, a copy its source node, a baseline its node), or by adopting the
  transaction's own pending upload. Chunk ids are never reused. So once no committed row holds
  an id, no row ever will again, and its object can be deleted whenever the worker gets to
  it. A restore needs no guard against a queued id: it holds its source row, and the worker
  drops a queued id that is still held. A later dedup by hash would add ids from no held row
  and would bring its own lock.
- **The unused-chunk check.** `mindmount_unused_chunks(ids uuid[])` returns the ids that no
  node and no version of the current tenant holds. It is a `SECURITY DEFINER` function, because
  under row-level security Postgres uses an index only for leakproof operators and the array
  operator `@>` is not one, so the GIN index would never be used. The tenant comes from
  `mindmount.tenant`, never from a parameter; with none set, the function returns nothing. It
  reads only the caller's tenant's rows and returns only ids the caller passed, so an id of
  another tenant is answered "unused" from the caller's rows, and its S3 key is built under the
  caller's prefix: no other tenant's object can be deleted through it. Each id is one probe of
  the GIN index of the tenant's own partition of each table.
- **Delete worker.** The job `object_deletes` (`jobs.object_delete_interval_secs`, default 60).
  Per tenant, it first moves stale pending uploads to the queue, then works through due rows in
  batches of 1,000, in three short transactions with none open across an S3 call:
  1. **Claim:** due rows (`FOR UPDATE SKIP LOCKED`) get `next_attempt_at` 5 minutes ahead (a
     lease), and the new time of each is returned.
  2. **Check:** in a tenant transaction, one statement calls `mindmount_unused_chunks` on the
     claimed ids and keeps those whose queue row still has the claimed time, read in one
     snapshot. A remover queues in the transaction that drops, so a check that sees the drop
     also sees the re-queue that moved the time, and the id waits another full grace.
  3. **Delete and settle:** the kept ids are deleted with `delete_many` (S3 `DeleteObjects`),
     then in one transaction the rows are locked in chunk-id order and removed: those of the
     deleted ids, and those of every other claimed id (still held, or re-queued) that are
     still at their claimed time.
  "Not found" counts as done, so the job is safe to run twice. A failed delete increments
  `attempts` and moves `next_attempt_at` by exponential backoff (from 1 minute, capped at 1
  hour), leaving its row; failures are logged with the tenant and counted in
  `mindmount_object_delete_failures_total`. A check that fails, or that runs with no tenant set
  (an error that is logged, with nothing deleted), counts its batch as failed and leaves its
  rows claimed until the lease ends, then they are tried again.
- **Grace.** A queued chunk id's first `next_attempt_at` is `clock_timestamp()` (not the
  transaction's `now()`, so a long remover transaction still moves a row the worker claimed
  past its claimed time) plus a fixed 1 hour, so a read that started before the drop works
  until it ends (a download slower than that can fail
  if its version is dropped meanwhile). Nothing but a read can name a chunk, since there is no
  presigned URL. An upload that never committed waits one hour too.
- **Accounting.** `mindmount_object_bytes_written_total{how="uploaded"}` counts chunk bytes
  sent to S3 (there is no copy inside S3), and `mindmount_object_requests_total{op}` counts S3
  requests by `put`, `get` and `delete`.

### Manifests and reads

`GET /v1/files/{path}?manifest`, honouring `If-Match` and `at`, answers `200` with JSON:

```json
{"chunk_bytes": 4194304, "size": 1073741824,
 "chunks": [{"id": "6f1c…", "hash": "<64 hex>"}, …]}
```

Chunk i covers bytes `i × chunk_bytes` up to `min((i + 1) × chunk_bytes, size)`, and `hash` is its
block hash. A file within the inline limit answers `"chunks": []` with its size, so clients need
no special case. It is about 110 bytes per chunk: 28 KB for 1 GiB. The same object is the
`manifest` field of a `PUT` or `PATCH` sent with `?manifest`. Chunk ids are visible to anyone who
can read the file; no route takes a chunk id, so an id is not a handle.

File bytes stream through the server: a `Range` (or the whole file) maps to the chunks it
covers, each is one ranged S3 `GET`, in order, 4 in flight, so the response reads ahead, and
nothing is buffered in full. The read's snapshot ends before the body streams; the delete grace
keeps the chunks of a version that is dropped meanwhile. A chunk read that fails because S3 is
down answers `503` with `Retry-After`. A chunk missing from S3 while a manifest names it is `500`
before the first byte of the body, or a cut response after it, with an error line naming the
tenant and chunk id (never the bucket endpoint); `chunks check` reports it.

### Copies

`PUT /v1/files/{dest}` with `x-mindmount-copy-source: <path>` (percent-encoded, with its leading
`/`) and, optionally, `x-mindmount-copy-source-if-match: <etag>`, and no body (a copy header with
a body is `400`). The destination's `If-Match` and `If-None-Match` apply as for any `PUT`, and
`?manifest` works. The token must read the source and write the destination; a source it cannot
read is `404`, the same as a missing one, a folder is `is_a_directory`, and a source whose ETag
is not `if-match` is `412`. The copy takes the source's path lock shared and the destination's
exclusive, and holds the source node `FOR SHARE`, because a save to the source is an `UPDATE`
and must wait. An inline source copies its bytes (and searchable text); a large source's
`chunk_ids` and `content_blocks` are copied as they are, with no S3 call. History, the change
row (`create` for a new file, `write` otherwise) and the response are the write path's. A copy
under an `Idempotency-Key` is recorded with its source and source tag, so the key matches only a
retry with the same source, destination and source tag; the same key with another source answers
`412`. Copies across tenants cannot happen: paths are per tenant.

### The chunks check command

`mindmount-server chunks check [--tenant T] [--queue-orphans]`, run with the server's config and
the app role, one tenant at a time under row-level security. For each tenant it lists
`{prefix}/tenants/{t}/chunks/` (S3 `ListObjectsV2`, paged), then, in one `REPEATABLE READ`
snapshot taken after the listing, streams the tenant's manifests, pending uploads and delete
queue against the listed ids. It makes two reports, as JuiceFS splits `gc` and `fsck`:

- **Orphans:** listed objects that no manifest holds and that are neither pending nor queued,
  each confirmed with a `HEAD` before it is reported. No grace is needed: at any moment a chunk
  object is in a manifest, a pending upload or the queue, or already deleted. One short
  exception: a pending upload the worker found stale and deleted, whose slow `PUT` lands
  afterwards, is an orphan until its request queues it again; a second run no longer reports it.
  A `PUT` that lands more than about 1 h 15 min late (the 15-minute stale limit plus the grace),
  re-queued by its upload guard between the worker's delete and its settle, can stay an orphan:
  the settle removes the row of a deleted id. `chunks check` reports it, and `--queue-orphans`
  queues it.
- **Missing:** manifest ids with no listed object, confirmed again with a fresh read and a
  `HEAD`. This report never changes anything.

Output is one JSON line per finding and a summary line on stdout; logs go to stderr. Exit code
`0` when nothing is found, `1` when anything is reported, `2` when the check failed for a tenant
or at all. `--tenant` takes the tenant's database id (the uuid in the chunk keys and in
`tenants.id`), not the external tenant name that `token mint --tenant` takes. `--queue-orphans`
only queues the orphans in `object_deletes`, due after the usual grace: the worker's own check
guards the delete, so the command never deletes.

### Writes (`PUT`, `batch`)

1. Content is stored first, outside any transaction: inline buffer or S3. The transaction
   only touches metadata.
2. The transaction:
   - resolves the path to its physical path;
   - takes advisory locks on the **physical** path (see below);
   - resolves again under the locks. If the physical path changed (a link or an ancestor
     moved in between), the transaction rolls back and retries, up to 3 times, then
     returns `unavailable`. A transaction the database ends in a deadlock or a serialization
     failure (writers that lock node rows by id, such as restore and purge, can meet writers
     that lock by path, such as a policy change or a move) runs again from its start the same
     way, within the same 3 attempts, then answers `unavailable` (`database busy; retry`). A
     batch item's deadlock ends the batch, which runs again whole;
   - locks the node row (`SELECT … FOR UPDATE`) or confirms it is absent;
   - checks `If-Match` / `If-None-Match`;
   - rejects writing a file at a path that has nodes under it (`is_a_directory`);
   - for new chunks, adopts the request's pending uploads (see "Content storage");
   - inserts the node with the inherited `acl_node_id`, or updates it **keeping its
     existing `acl_node_id`** (a file that is its own carrier stays one); `version + 1`;
   - writes the audit row (`create` or `write`) with the node's carrier;
   - writes or merges the version if the folder's history is on, and ends the file's newest
     version if it is not (see "Versions on the write path");
   - queues the chunk ids that left the row (see "Content storage");
   - commits.
3. **Locks.** Shared locks on every ancestor of the physical path, an exclusive lock on
   the physical path itself, taken in sorted order. They serialize "create file `/a`"
   against "create `/a/b`" (invariant 2), and a write against a move, delete, or ACL
   change of any folder above it. Locking the virtual path is not needed: the data and
   the access check both live at the physical path, and a link removed after resolution
   does not change where the write lands.
4. **Parents are implicit.** No rows are created for parent folders.
5. **`batch`** does the same for all its puts and deletes in one transaction, lock first:
   locks on every requested path and its ancestors in one sorted pass, then one grouped
   resolver query (a path that crosses a link rolls back and runs resolve, lock, resolve
   again in a fresh transaction), then bulk statements (one delete, one `UPDATE` for existing
   files, one `INSERT` for new ones, one audit insert).
   - **Each item answers for itself.** A malformed request is refused whole before any
     database work; otherwise an item that fails a check gets its own error and the others
     are written. If a bulk statement fails, the whole transaction rolls back; a fresh
     transaction checks the items again and writes the ones that pass one by one, each under
     its own savepoint. A deadlock or serialization failure instead runs the whole batch
     again in bulk. Details: `docs/specs/2026-11-14-speed-batches.md`.
   - **`key`** per item works as the `Idempotency-Key` header: a recorded key answers with
     its recorded result.
   - **`external_key`** upserts at the same path only. If the key already belongs to a
     node at a different path, the item fails with `external_key_conflict`; the client
     moves the node with `/v1/move` first. Moving by key inside a batch is future work.
6. **`media_type`** comes from `Content-Type`, or is guessed from the extension.

### Delta writes

`PATCH /v1/files/{*path}` stores a new version built from the version `If-Match` names and a
librsync delta (design: `docs/specs/2026-11-15-large-file-writes.md`). The mount sends one for
a change to a file over the inline limit, so an append or a small edit costs about the size of
the change on the network.

1. **Check the request**: `If-Match` present, the expected hash (if any) well formed.
2. **Read the base** in a short read transaction: resolve, write access, the node and version
   equal to `If-Match` (else `412 version_conflict`, after which a recorded key answers its
   replay), its storage (inline bytes, or its manifest and size), the tenant's
   settings. No body byte is read before it ends.
3. **Build the new content**, holding an upload slot. The body is parsed as it arrives by a
   streaming decoder (`mindmount-proto`, module `delta`): `LITERAL` bytes follow in the body,
   `COPY` names a range of the base, at any offset and in any order. A bad magic, a reserved
   opcode, a zero-length command, a `COPY` past the base, data after `END` or a body that ends
   before it is `400 invalid_request`; a result over `max_file_bytes` is `413`, found while
   parsing.
   - A base in chunks is built **block by block**. An output block that the delta's `COPY`
     commands cover exactly as base block i, at the same position, keeps base chunk i's id and
     block hash: nothing is read or written for it. This is by reference to the base the delta
     names, never by comparing hashes, so a block shifted by whole blocks is not reused. Any
     other block is built from its literals and ranged `GET`s of the base chunks its copies
     name (only those bytes), hashed, and written as a new chunk, registered as a pending
     upload first, as an upload's chunks are. An append rewrites the last block and adds the
     new ones, a change in place rewrites the blocks it touches, and an insert shifts every
     later block and rewrites them.
   - An inline base is small: the result is produced in order (literals, and slices of the
     base) and stored by the same ingest as a `PUT`, inline or as new chunks.
   - **Rehash.** The content hash comes from the block hashes, as for a `PUT`: kept blocks
     keep theirs and every other block is hashed from its bytes. The expected hash, if sent,
     is checked before the write commits; a mismatch refuses it (`422 content_mismatch`) and
     its new chunks are queued.
   - A base chunk gone meanwhile (the base replaced, then deleted after its grace) answers
     `412`.
4. **Commit** as a `PUT` does, with the `If-Match` precondition: the audit row (`write`), the
   version rules (a save), the queue of the chunk ids the new manifest dropped, the
   idempotency record (kind `patch`). The node row is locked `FOR UPDATE` only here, and the
   write is refused with `412` if the version moved since the base was read; an unchanged
   version means the locked row still holds the kept ids. A lost race is `412` and the new
   chunks are queued.

No transaction or lock is held while the server talks to S3.

**An early answer drains the body first.** A replay, a `412` or a header refusal decided before
the body ends would otherwise be sent while the client is still sending, and the close that
follows with unread bytes resets the connection, which can wipe out the answer (a proxy that
forwards the whole body before reading the answer). So the handler reads and drops the rest of
the body first, at most 8 MiB or 5 s, then answers anyway. Only authenticated requests are
drained: a refusal by an extractor (authentication, a bad `Idempotency-Key`, a path outside the
token's `paths`) is not. A retried `PATCH` body over 8 MiB answered early can still lose its
answer to a reset.

`mindmount_object_bytes_written_total{how="uploaded"}` counts the chunk bytes sent to S3 by
every write; a save writes at most 4 MiB for each block it touches, plus the bytes of a new
upload.

### Edit

1. Lock the row and check `if_version`.
2. The file must be text: content in `content_text`, or a file in chunks of at most 5 MB,
   which is fetched, edited and stored again as new chunks. Binary content, in Postgres or S3, gives
   `invalid_request` ("file is not UTF-8 text").
3. `old` must occur exactly once unless `replace_all` is set. Zero occurrences, or
   several without `replace_all`, gives `invalid_request`.
   - The result's size is computed before replacing anything; above the edit limit (5 MB, the
     same as for text stored in S3) the error is `too_large`, so a `replace_all` cannot exhaust memory.
   - `new` must not contain NUL.
4. Bump the version, write the `edit` audit row and the version rules of "Versions on the
   write path", all in one transaction. A result over the inline limit is uploaded after the
   locked transaction rolls back, with no transaction open, and committed with the version read
   first as an `If-Match`: a lost race answers `version_conflict`.

### Move

- **Updates:**
  - A file move updates `path`.
  - A folder move is one range update:
    `path = :to || substr(path, length(:from) + 1)` over
    `path >= :from || '/' AND path < :from || '0'`, plus the anchor at `:from` if any.
- **Permissions follow the location:**
  - Moved nodes whose carrier lay outside the moved subtree take the destination's carrier.
  - Anchors inside the subtree keep their entries.
- **All or nothing:** the caller needs write access on the destination and on every moved
  node. When the source is, or contains, a file or folder with its own ACL, the caller also needs write
  access on the carrier that governs the source's parent. Otherwise the error is `forbidden` and
  nothing moves. Design: `docs/specs/2026-12-27-parent-write-and-kept-permissions.md` (folders),
  `docs/specs/2026-12-27-restore-keeps-acl-and-file-removal.md` (files).
- **Rejected:**
  - a folder moved into itself;
  - an existing destination, unless `overwrite` is set (file onto file only);
  - a folder move whose rebased descendant paths would exceed the path limits;
  - a move that would leave a link targeting one of its own ancestors.
- **Overwrite** is a save of the destination file, since many programs save by renaming a temp
  file over the old one. The destination keeps its node (id, versions, links, metadata, external
  key, ACL) and takes the moved file's content, by reference when it is in S3, and its media type;
  the moved file is deleted, and its own ACL entries with it. The caller needs write access on both
  files. So it does what a copy and a delete do, and never changes who can read the destination.
  A file moved to a free path keeps its own ACL. Design:
  `docs/specs/2026-12-27-keep-a-file-on-rename-over.md`.
- **Links** reference targets by ID, so links into the moved subtree keep working.
- **Locks:** exclusive advisory locks on the physical `from` and `to`, shared locks on
  their ancestors, then resolve again under the locks as in "Writes". Writes inside the
  folder hold a shared lock on it as an ancestor, so a move and a concurrent write to the
  same folder are serialized.
- **Audit:** one `move` row per moved node, sharing an `operation_id`, recording both the
  new carrier (`acl_node_id`) and the old one (`old_acl_node_id`). In a folder whose history is
  on, a move also makes a move version per moved file. A move over a file writes no `move` row: it
  writes a `write` row for the destination and a `delete` row for the moved file, and versions as a save and a delete do.

### Delete

- **File:** delete the row and write a `delete` audit row with the last content hash. In a
  folder whose history is on, also a delete version. A file with its own ACL needs write access above
  it, as in a move.
- **Folder:** all or nothing, like a move. It needs write access on every carrier in the
  subtree, including anchors, and the same access above a file or folder with its own ACL as a move (see
  invariant 4). It takes an exclusive advisory lock on the
  folder path and shared locks on its ancestors.
- **Links:** links targeting deleted nodes are removed by the cascade. Each gets an
  `unlink` audit row in the same transaction; the service collects them before the delete.

### ACL changes

Reads filter on the stored `acl_node_id`, so every change to which node is a carrier must
rewrite the inheriting nodes in the same transaction (invariant 6).

- **Locks.** Exclusive advisory lock on the carrier's physical path and shared locks on
  its ancestors. Every write, move, and delete under that path holds a shared lock on it
  as an ancestor, so ACL changes are serialized against them.
- **A new carrier at `P`** (via `PUT /v1/acl` on a path that is not yet a carrier):
  create the anchor if `P` is a folder without one, set its `acl_node_id` to itself,
  insert the entries, then:

  ```sql
  UPDATE nodes SET acl_node_id = :new_carrier
  WHERE tenant_id = :tenant
    AND path >= :p || '/' AND path < :p || '0'
    AND acl_node_id = :previous_carrier;
  ```

  Nodes under a nested carrier point at that nested carrier, so the
  `acl_node_id = :previous_carrier` condition leaves them, and their overrides, untouched.
- **Replacing entries on an existing carrier:** replace the rows in `acl_entries`. No node
  changes; reads pick up the new entries immediately.
- **Removing a carrier** (`DELETE /v1/acl` or `DELETE /v1/anchors`): the same update in
  reverse, pointing the nodes that referenced it at the parent carrier, then delete its
  entries (and the anchor row, when it is being removed).
- **Audit.** One `acl` row on the carrier for each change, recording the principal and actor
  and the new entries in `context`.

The root anchor `/` is always a carrier. Its entries can be replaced but it cannot be
removed.

### History policy

- `PUT /v1/anchors {path, history: "on" | "off" | null, window_days?}` sets the policy; it is
  inherited from the nearest anchor that sets one, and a subfolder can override it. The root sets
  nothing by default. Each change writes one `policy` audit row recording `history` and
  `window_days`.
- **History window.** Days a version is kept after its state ended (1 to 365, default 30),
  copied onto each version when it is made. Changing it updates the anchor's versions and folder
  rows; shrinking takes effect at the next expiry pass.
- **History start** (`history_since`): when history last turned on for the folder. **History
  end** (`history_until`): when it last turned off. A folder view before the start, or after the
  end, is refused (see "History access"), since changes made while it was off have no versions.
- **Turn-on.** A policy change that makes files versioned (on, or `null`/removal of an `off`
  anchor under an `on` one) writes, in the same transaction, a **baseline** version for each such
  file (or resumes its ended version when nothing happened to it since), and the folder rows. Over
  `limits.max_subtree_nodes` entries below the anchor the request is `too_large`: turn history
  on per subfolder.
- **Turn-off** changes no version: versions age out under their own window and stay readable
  meanwhile.

### Versions on the write path

Every committed change of a file whose folder is versioned now makes a version, under the path
locks and the node row lock the write already holds; a file in a folder not versioned now never
gets a new version.

- **Content.** A version holds its own content, copied when it is made: the inline bytes, or a
  copy of the live file's manifest, which shares its chunks (no S3 call), so a chunk is released
  only when no node and no version holds its id. A delete version has none.
- **Kinds.** `save` (write, edit, delta write), `create`, `restore`, `move`, `delete`, `baseline`.
  Metadata, ACL and link changes make none. A save whose hash equals the live file's makes none.
- **Newest version.** Every new version supersedes the file's previous newest version and becomes
  the newest: `nodes.history_change_id` names it. A content change, a delete, or a move that
  leaves the file in unversioned folders, while its folder is not versioned now, ends the newest
  version instead and clears the pointer, so a read at a moment never shows an older state as
  current.
- **Merge.** A save merges into the newest version, when a save started it, by the same
  principal and actor in the same clock minute and while the folder is versioned now, instead
  of adding a version. The audit log still records every save; a merged-away save has no
  content to restore.
- **Folder versions.** While a folder's parent is versioned, `folder_versions` rows record when
  the folder started (its first entry) and ended (its last entry left), under per-folder advisory
  locks, so a point-in-time view reads only direct children.

### Expiry

The `maintenance` job removes, per tenant, versions and folder versions whose `expires_at` has
passed, oldest first, locking node rows (skipping locked ones), then version rows. Rows are
deleted, a `history_change_id` naming a removed version is cleared, and the chunk ids that left
the rows are queued in one statement, with no cap and no lock (the delete worker deletes the
ones no row holds). It sets the gauges `mindmount_history_versions{tenant}` and
`mindmount_history_bytes{tenant}`; the bytes are logical (a chunk several versions share counts
once per version), not storage. Every version holds its own copy of its content or manifest, so
the order never matters.

### Purge

`POST /v1/history/purge {path, before?, dry_run?}` (`fs:admin`) removes versions whose path is at
or below `path`, or whose node's current path is, that started before `before`, and the ended
folder rows likewise. It never removes a file's newest version or an open folder row: it removes
the past, never the present. Removal is the same as expiry's, in one transaction; over
`limits.max_subtree_nodes` versions it refuses with `too_large`. A purge of `/` holds the path
lock and blocks writes in the tenant while it runs (bounded by that cap), and its candidate scan
reads every node id of the tenant before the cap applies. One admin-only `purge`
audit row records the count and bytes. A purge that removes only folder rows answers `versions:
0`.

### History access

The audit log and old content follow different rules. Old content follows the file's current
access, as in Google Drive: whoever may read a file now sees its history.

- **Old content and version lists** (`?at=`, `GET /v1/versions`, point-in-time views, restore
  sources): every version of a file is shown to whoever may read the file now, wherever the
  version was written; the carrier recorded when it was written is not checked. A version
  written under a hidden folder shows once the file moves to a readable folder; a file moved
  under a restricted folder hides all its versions. For a deleted file, the callers who may
  read the carrier recorded on its delete change see it while that carrier's node exists; once
  it is gone, only admins. A past folder follows the same rule: while it is live (it has live
  entries), the caller must read the current carrier of its path; once it is gone, its own
  carrier when it ended (`ended_carrier`) while that node exists, and admins only after that. So
  a restricted folder deleted with its files hides its name too, and a past folder may list
  with all its files hidden. Not found and forbidden both answer `not_found`.
- **`GET /v1/changes`** is the audit log, not old content, and keeps its row rule: a row is
  visible when the caller can read its recorded `acl_node_id` and, if the node still exists, the
  node's current carrier. If the recorded carrier no longer exists, only `fs:admin` sees it.
- **Move rows** are visible when the caller can read either side. The side the caller
  cannot read is redacted: the path is returned as `null` with `"redacted": true`.
- **`acl`, `policy` and `purge` rows** are visible to `fs:admin` only. A `policy` row's context
  says what happened to the anchor: `history` and `window_days` for a set, `created_for_link` or
  `created_for_acl` for an anchor created by a link or an ACL, `deleted` for a removal.
- **A moment** (`at`) is a change id or an RFC 3339 timestamp. A timestamp means the last change
  whose `created_at` is at or before it, found with one probe of `changes_created`; from there
  change ids order everything. The rule is what was at this path at this moment: a path reused
  by another file reads the file that was there at `at`. A version answers for a moment only
  while its state still held; a delete, a move out of versioned folders, or a save after history
  was turned off answers nothing (`not_found`), never an older state.
- **Point-in-time view** (`GET /v1/list?at=`): the files directly in the folder at that moment
  and the folders directly in it (`folder_versions`), read through `versions_parent` and
  `folder_versions_parent`, never the whole subtree. It is refused ("history starts at <time>
  under <folder>", "history was off from <time>", or "no history is kept for <folder>") where
  history did not cover the moment, so a view is never partial. The folder is named only when
  the caller can read it. `stat?at=` of the folder whose anchor turns history on, when its parent
  is not versioned, answers `not_found` (no folder row is kept for it); `list?at=` of it works.
  `list?at=` of a folder that did not exist at that moment may answer an empty listing rather
  than `not_found`. Pages are filled by scanning batches up to a cap and answering `next_cursor`, so a short page
  means more may follow.
- **Restore** needs `fs:versions` and `fs:write`: read access to the source (as above) and write
  access on every touched path, checked up front. It writes new versions and never rewrites
  history, so it can be undone. A file comes back to `to` (default `path`) as a `restore`
  change, copying the version's manifest (its chunks are shared) or inline bytes (no S3 call); a deleted file restored to
  a free path returns as itself, with its old node id, and its history continues. A taken path is
  `already_exists` unless `to` names another path or `overwrite` is set. A folder restore is all
  or nothing in one transaction under an exclusive path lock: inside folders versioned now it
  writes back changed files, returns deleted and moved-out files, and deletes files that did not
  exist at `at` (as delete versions, so recoverable); in an unversioned folder a file returns only
  where the path is free, and nothing is deleted or overwritten. A link, an anchor or a taken
  path the view needs refuses the whole restore (`already_exists`, naming the visible paths).
  Links and anchors are never touched. It has no `overwrite`, at most
  `limits.history.max_restore_files` (1,000) files, and `if_unchanged_since: <change id>` refuses
  with `version_conflict` if anything under the folder changed after it.
- **`paths` applies to history too.** A version, listing entry or restore source whose path is
  outside the token's `paths` is left out, for `fs:admin` as well; a requested path outside them
  keeps its `403 forbidden`.

Design and rules of every step: `docs/specs/2026-11-13-file-history.md`.

### Listing and tree

- **Listing** skips from child to child over the `(tenant_id, path)` index. It probes for
  the first readable row after a bound, then jumps past that child's subtree. Measured at
  about 0.5 ms for the first 100 children of a 20k-entry folder.
  - Children are files, links (with their target path), anchors, and implicit folders
    derived from deeper paths.
  - Sort order is by name in byte order, with no folders-first ordering.
  - The cursor is the last name returned.
  - **Folders the walk passes over.** The walk runs in path order, but `/` sorts after
    characters such as space, `-` and `.`, so the folder `notes` (at `notes/…`) comes
    after `notes-old.md` and `notes.md` in the index, while it comes first by name. A
    folder can be missed this way only if its name is a proper prefix of a name the walk
    visited and the next character sorts before `/`: any other folder differs from the
    visited name inside its own name, so it sorts before it and was already visited.
    After each walk, one batched indexed query probes those candidate prefixes, the
    folders found are merged in, and the page is sorted and cut by name.
  - Totals above 1,000 are reported as `1000+`.
- **Tree** walks the same way, with the per-folder and total caps.

### Search through links

- **Scope discovery.** A recursive query collects `(physical, virtual)` folder pairs:
  - It follows only links with `traverse = true` whose target the caller can read.
  - It detects cycles (`CYCLE … SET is_cycle`) and stops at 4 link levels and 50 scopes.
- **Scanning.** Each scope is scanned in its own `LATERAL (…) OFFSET 0` subquery, with the
  ACL filter `acl_node_id = ANY((SELECT ids FROM readable)::uuid[])` inside the scan.
- **grep:**
  - Patterns use Rust `regex` syntax, which runs in linear time.
  - Grep reads one SQL fragment, `SEARCHABLE_TEXT_SQL`: the file's searchable text,
    `n.content_text`, read directly by the page query. Text extracted from documents will
    land in that column.
  - `regex-syntax` extracts the literals every match must contain. SQL keeps only
    candidate files whose searchable text contains them (`LIKE ANY`, or a `lower(...)`
    comparison when case-insensitive), and Rust matches the candidates for the real
    result. The pre-filter never drops a true match, and only one regex engine decides.
  - A pattern with no required literal scans every file in scope with searchable text,
    within the time and byte limits.
  - Files without searchable text (`content_text` is `NULL`: binary files and files in S3)
    are counted in `skipped_files` and never read.
- **glob:**
  - The pattern's literal prefix becomes a path range.
  - `**/name.ext` patterns use the `(tenant_id, name, path)` index.
  - `globset` does the exact matching.
  - Results are sorted and capped.
- **Deadlines bound the database too.** Each search query runs with
  `SET LOCAL statement_timeout` set to the remaining time budget. A timeout ends the search
  with `truncated_reason: time` and the results found so far.
- **Case-insensitive pre-filter.** Literals are lowercased in ASCII, and the SQL side
  lowercases with `lower(translate(text, 'Kſ', 'ks'))`. The Kelvin sign and the long s
  are the only non-ASCII characters whose case folding is an ASCII letter, so the
  pre-filter never drops a match the Unicode-aware regex would find. A non-ASCII literal
  disables the pre-filter.
- **Index-usage rules** (learned from the VFS benchmarks under row-level security):
  - Compare indexed columns only to literals, parameters or scalar subqueries.
  - Never use `IN (SELECT …)` for the ACL filter.
  - `tenant_id` leads every predicate.

### Change feed

The change feed (spec `2026-11-16-change-feed.md`) tells a mount of the changes in the folders
it subscribed, so it can answer from its cache past 1 s.

- **Hub.** Each instance holds its feeds' folder subscriptions in memory: tenant → folder path
  → connections, and per connection its tenant, caller and folders. Nothing is stored in
  Postgres and no sticky routing is needed: a mount that reconnects to another instance
  subscribes there again, from its cursor.
- **Check task.** One per instance, every `feed.check_interval_ms`, only while some connection
  has a subscription or a subscribe waits. It owns the hub alone: a connection's task sends it
  commands (register, subscribe, unsubscribe, drop, start over) through an inbox drained in
  order at the start of each check, and it sends each connection its frames through that
  connection's bounded queue (1,000 messages). A check runs in one read-only `REPEATABLE READ`
  transaction with a statement timeout (`feed.check_statement_timeout_ms`, 1 s) and a savepoint: it takes the check's snapshot, catches up the waiting
  subscribes from their cursors (once per `subscribe` message, at most 10,000 rows read of the
  tenant, else `start_over`), reads every tenant's new rows through `mindmount_feed_rows`
  (at most `feed.check_row_limit` + 1), drops the rows of tenants it does not serve, reads the
  rest's node facts, matches rows to subscriptions, then reads every group's carriers and stat
  in one call of `mindmount_feed_groups` and builds the lines. It queues each connection's
  `lines`, `confirmed`, any `start_over`, then the `cursor` (the check's snapshot), which becomes the
  instance's last finished snapshot. A `lines` frame is serialized once per caller and list
  of lines; the `cursor` per connection when it is written, so its `age_ms` includes the wait
  in the connection's send queue. `hello` takes its cursor from a cell that holds
  that snapshot, without the hub; an instance with none takes `pg_current_snapshot()`.
- **Failures.** A group whose reads fail gets no lines and its connections `start_over`; the
  other groups' lines and the cursor go out. After 3 failures of a group in a row its
  connections close with 1011. A failure that aborts the whole group call (a statement
  timeout) rolls back to the savepoint (same snapshot) and reads each group again in its own
  call, so only the groups that fail again fail; more than 3 such groups, or more than 3 s,
  and the whole check fails. Any other error fails the whole check: no cursor, and the next
  check retries from the same snapshot. After 2 failed checks in a row, or a read over
  `feed.check_row_limit`, the instance takes a fresh snapshot and sends every connection
  `start_over`, once per streak of failures.
- **Connection lifetime.** A random age between `feed.connection_age_min_secs` and
  `feed.connection_age_max_secs`, then `going_away {age}` and 1001. At a drain every feed gets
  `going_away {drain}` and 1001 at once. The server answers the mount's pings.
- **Settings** (`[feed]`, env `MINDMOUNT_FEED__<KEY>`): `max_connections` (10,000 per instance;
  0 refuses every feed), `max_folders` (2,000 per feed), `check_interval_ms` (250, at least 1),
  `idle_secs` (20, sent in `hello`), `connection_age_min_secs` (600) and
  `connection_age_max_secs` (900; min at most max), `check_row_limit` (50,000, at least 1),
  `check_statement_timeout_ms` (1,000, at least 1: how long one statement of a check may run).
- **Metrics** (`/metrics`): `mindmount_feed_connections` and `mindmount_feed_folders`
  (gauges), `mindmount_feed_lines_total{kind}` (`entry`, `gone`, `relist`, `ended`),
  `mindmount_feed_frames_total`, `mindmount_feed_start_overs_total`,
  `mindmount_feed_check_seconds` (histogram, per check, labelled `outcome`: `ok` or `failed`),
  `mindmount_feed_check_failures_total{reason}` (failed checks: `timeout` or `error`),
  `mindmount_feed_group_failures_total{reason}` (groups whose reads failed in a check that
  went on), `mindmount_feed_rows_read_total`,
  `mindmount_feed_statements_total` (statements sent to Postgres: the checks', the catch-ups'
  and the feeds' opening snapshots) and `mindmount_feed_catch_ups_total`.

### Reads

- Resolve the path, check access, then serve.
- Read endpoints run in a `REPEATABLE READ READ ONLY` transaction, so the metadata, ETag
  and content of a response all come from one snapshot. Readers never take locks.
- Content in Postgres, text or binary, is returned directly by the read rule, with `Range`
  support. Content in S3 is streamed from its chunks through the server, with `Range` support
  (see "Manifests and reads").
- Every response carries an `ETag`; `If-None-Match` returns `304`. A read at a moment's ETag
  is `"{node_id}:c{change_id}:{first 8 hex of content_hash}"` and honours `If-None-Match` and
  `If-Match` the same way.
- Reads at a moment (`?at=`) follow "History access".

## Errors

| HTTP | `code` | When |
|---|---|---|
| 400 | `invalid_path`, `invalid_request` | Bad path, bad regex or glob, `edit` text not found or ambiguous, a malformed delta or expected hash, `PATCH` without `If-Match`, a malformed JSON body or query string, an unknown field in a request body, a request body idle past `limits.body_idle_timeout_secs` |
| 401 | `unauthenticated` | Missing, expired, or untrusted token |
| 403 | `forbidden` | Readable but not writable; missing scope; `paths` restriction; admin action without `fs:admin` |
| 404 | `not_found` | Missing, or not readable by the caller |
| 409 | `already_exists`, `not_a_directory`, `is_a_directory`, `link_loop`, `external_key_conflict` | Structural conflicts on readable paths; a batch item's `external_key` belongs to a node at another path, including when a concurrent batch claimed it first |
| 412 | `version_conflict` | `If-Match`, `if_version` or `if_unchanged_since` mismatch; a delta write's base gone |
| 413 | `too_large` | A size limit was exceeded, including a request body over its route's limit and a delta's result over `max_file_bytes` |
| 422 | `content_mismatch` | The result's content hash differs from `x-mindmount-content-hash` (`PUT`, `PATCH`); nothing is stored |
| 422 | `delta_too_complex` | A delta holds more than 65,536 `COPY` commands; nothing is stored, and the whole file is accepted |
| 503 | `unavailable` | Postgres or S3 unreachable, a draining instance or one at `feed.max_connections` (`GET /v1/feed`), no upload slot within `limits.upload_slot_wait_secs`, no buffered-body slot within `limits.buffered_body_wait_secs`; includes `Retry-After`; the buffered-body cap's 503 also carries `x-mindmount-not-started: true` |

- Logs carry the `request_id` and never include tokens, content, or metadata values.
- A batch refused whole because of one item (the same path twice, a path above another
  item's, a put without its part) adds that `item_index` to the error body. Any other
  failure of an item, such as `link_loop`, `not_a_directory` or two items whose physical
  paths would make one file the ancestor of another, is that item's own result.
- Search returns partial results flagged `complete: false`, with `truncated_reason` set to
  `time`, `bytes`, `scopes` or `limit`, instead of failing.
- A failure partway through never leaves a partial file:
  - an S3 error aborts the upload before any database change;
  - a database error after the upload leaves its chunk ids in the pending uploads or the delete
    queue, and the delete worker removes the objects. A write whose pending upload was already
    queued answers `unavailable` (retry).

## Limits

All limits except the batch caps are configurable, and all apply per instance. Defaults:

| Limit | Default |
|---|---|
| Max file size | 5 GiB |
| Inline content, text or binary (tenant setting `inline_max_bytes`) | 256 KB |
| `edit` on a text file stored in S3 | 5 MB |
| `batch` (fixed constants, not settings) | 1,000 items, 64 MiB of put bodies plus 8 MiB for the item list and part headers |
| `read-batch` | 32 MB per response |
| `list` page | 1,000 |
| `tree` | depth ≤ 10, 20 per folder, 500 total |
| Nodes in a folder delete or move; entries below an anchor whose policy change versions files; versions a purge removes | 100,000 |
| Files a folder restore writes, returns and deletes (`limits.history.max_restore_files`) | 1,000 |
| History window (per folder, days) | 1 to 365, default 30 |
| `glob` results | 1,000 |
| `grep` | 1,000 matches; 50 scopes; 10 s; 200 MB scanned without a literal |
| Link hops when resolving / link depth when searching | 8 / 4 |
| Path / segment / depth | 4,096 / 255 bytes / 128 segments |
| `COPY` commands per delta | 65,536 (`422 delta_too_complex`) |
| Feed cursor / folders per feed message | 8 KiB / 2 x `feed.max_folders` |
| Metadata header / context header | 4 KB / 1 KB |
| Concurrent large uploads per instance | 32 |
| Change feeds per instance / folders per feed (`feed.max_connections` / `feed.max_folders`) | 10,000 / 2,000 |
| Rows one feed check reads / one feed catch-up reads (`feed.check_row_limit` / fixed) | 50,000 / 10,000 |
| Messages queued per feed connection (fixed) | 1,000 |

## Background jobs

`serve` runs two jobs, `maintenance` (history expiry, idempotency-key prune;
`jobs.maintenance_interval_secs`, default 300) and `object_deletes` (the delete worker;
`jobs.object_delete_interval_secs`, default 60). Every instance checks every 30 s whether a job is
due. The time of each job's last finish is a row in `job_runs`, so the schedule is shared by all
instances and survives restarts. A job runs on one instance at a time, the one holding its Job lock
(a transaction-scoped Postgres advisory lock, held for the run). If the lock transaction ends early,
the run goes on and another instance may start the same job; every job is safe to run twice at once.
The work of each job:

- **Expiry** (`maintenance`), as defined in "Expiry".
- **Idempotency-key prune** (`maintenance`): keys older than `jobs.idempotency_retention_secs`.
- **Delete worker** (`object_deletes`), as defined in "Content storage": deletes the objects
  of queued chunk ids that no row holds, after their grace, and moves pending uploads whose
  heartbeat stopped to the queue.

## Object storage

```rust
#[async_trait]
pub trait BlobStore: Send + Sync {
    /// Writes `bytes` as the whole object `key`, with one plain S3 `PUT`.
    async fn put(&self, key: &ChunkKey, bytes: Bytes) -> Result<(), BlobError>;
    async fn get(&self, key: &ChunkKey, range: Option<ByteRange>) -> Result<ByteStream, BlobError>;
    async fn head(&self, key: &ChunkKey) -> Result<Option<BlobMeta>, BlobError>;
    /// Deletes up to 1,000 keys in one call (S3 DeleteObjects); a missing key counts as done.
    async fn delete_many(&self, keys: &[ChunkKey]) -> Vec<(ChunkKey, Result<(), BlobError>)>;
    /// Every key under a folder prefix, paged as the stream is read: only `chunks check` lists.
    fn list(&self, prefix: &str) -> BoxStream<'static, Result<ChunkKey, BlobError>>;
}
```

```toml
[blobs]
backend = "s3"                    # the only variant in v1
bucket = "mindmount"
region = "us-east-1"
endpoint = "http://s3:9090"       # optional: s3mock, R2, …
force_path_style = true
# credentials: the standard AWS chain (env, IAM role / IRSA, profile); never in the file
```

`S3BlobStore` wraps `object_store`'s S3 client. GCS and Azure become new config variants
and implementations later. Local development and tests use `adobe/s3mock:4.7.0`, the
image the rest of the repository already uses. s3mock does not verify signatures, so
tests can assert that a chunk is written, read in ranges and deleted.

## Testing

- **Unit tests:**
  - path normalization and percent-decoding;
  - glob-to-path-range conversion;
  - regex required-literal extraction;
  - ACL evaluation (nearest carrier, groups, `tenant:*`, scopes, `paths`);
  - JWT validation (issuer, audience, expiry, algorithm allow-list).
- **Integration tests** against Postgres 17 and RustFS in containers, covering every
  endpoint, plus these suites:
  - **Tenant isolation:** a token for tenant A reaches nothing of tenant B through any
    endpoint, including links, lookup, changes, versions, readable-ids and chunk reads.
  - **ACL matrix:** users, groups, `tenant:*`, explicit versus inherited entries,
    admin-only carriers, the `paths` restriction (including on `fs:admin` tokens).
  - **ACL changes:** restricting a folder immediately hides its existing files; nested
    carriers keep their overrides; removing a carrier restores inheritance; overwriting a
    file that is its own carrier keeps its ACL; invariant 6 holds after every operation.
  - **Links:** `traverse`, cycles, link-to-link flattening, link-to-ancestor rejection,
    the cascade on target delete, escaping a `paths` restriction; a hidden link to a
    readable folder is unusable through list, search and prefix reads; concurrent links
    to the same implicit folder.
  - **Paths in URLs:** decoded once (`a%20b` and `a b` are different files; `%2F` is
    rejected), tested over HTTP.
  - **Listing:** pages at every size return each child exactly once in name order,
    including a folder `notes` beside `notes-old.md` and `notes.md`.
  - **Concurrency:** the file-versus-folder race, `If-Match` conflicts, concurrent edits,
    a folder move during writes, a write through a link while the link's target moves,
    an ACL change during writes.
  - **Streaming:** peak RSS stays bounded while uploading 1 GiB; abort on disconnect.
  - **Content storage:** an id is deleted only after the check finds that no row holds it; a
    restore or copy racing the release of its chunks, and expiry racing a save, never lose
    content (each ends with `chunks check` finding nothing); an id re-queued between the
    worker's claim and check, and between its check and settle, keeps its object and row; a
    pending upload's heartbeat, and a write whose pending upload the worker queued first
    fails; the delete worker's grace, lease, backoff and "not found"; the unused-chunk check
    answers from the caller's tenant only, and nothing with no tenant set; a save writes at most
    4 MiB for each block it touches; the copy route; `chunks check` and its exit codes.
  - **Batch writes:** all or nothing with `item_index`; `external_key_conflict`; two items
    nesting through a link are rejected.
  - **Resource bounds:** `replace_all` growth, prefix read-batch over many empty files,
    grep over a file with many matching lines, and a search hitting its time budget all
    stay within their limits.
  - **Audit and history:** an audit row for every change everywhere; versions only where
    history is on; moves visible through `old_path`; restore.
  - **File history:** the content invariant, checked after every step of hand-written tests and
    of seeded random sequences (save, merge, move, delete, restore, policy changes, expiry,
    purge, the delete worker, two-session races) against a model.
  - **History access:** a file's history follows its current access; move rows redact the
    unreadable side; a path reused by another file reads the file there at that moment; deleted
    files' versions by `node_id`; `acl`, `policy` and `purge` rows admin only; the scopes
    `fs:history` and `fs:versions`; a `paths`-restricted token (also `fs:admin`) cannot read,
    list or restore history from outside its paths.
  - **Change feed:** lines for each change in a subscribed folder and its ancestors; an
    out-of-order commit read once; catch-up and `start_over`; access changes and `policy` rows;
    links; failed checks and failed groups (1011); the limits and close codes; two instances
    on one database.
  - **Tenant isolation through the feed functions:** each row comes back with its own tenant;
    after a check no tenant is set on the connection; the app role still cannot read `changes`
    across tenants without `mindmount_feed_rows`; `PUBLIC` cannot execute any of the three; the
    two caller's-rights functions are not `SECURITY DEFINER`.
- **Query-plan tests:** `EXPLAIN` as the row-level-security role. Fail if stat, read,
  list, resolve or the change-log queries plan a full scan of `nodes` or `changes`. The feed's
  statements (the check's two, kept as Rust constants a test finds in the migration, and the
  catch-up) use `changes_xid` and `changes_tenant_xid` in every partition, with no `Seq Scan`.
- **Benchmark harness** (manual or scheduled, not CI): one tenant with 110k nodes plus
  noise tenants. Server-side targets:

  | Operation | Target |
  |---|---|
  | stat, inline read | p99 < 10 ms |
  | list, first page | < 5 ms |
  | literal grep over 110k files | < 500 ms |
  | 1,000-file `batch` | < 300 ms |

- **CI:** a GitHub workflow filtered to `apps/mindmount/**` that runs
  `cargo fmt --check`, `cargo clippy -D warnings`, `cargo test`, and a Docker image build.

## Prior art

- **TigerFS** (timescale/tigerfs, MIT) — reviewed as a reference, not a dependency.
  Lessons taken:
  - audit rows are kept one per file;
  - history captured in the same transaction as the change;
  - path-cache and stat-cache ideas for spec 3.

  Not used: it keeps one Postgres table per workspace, needs TimescaleDB for history, has
  no per-user permissions, and has no folder links.
- **Supabase Storage, PostgREST, Hasura** — external-JWT trust model.
- **Earlier in-app VFS benchmarks** (this design's predecessor brainstorm) — stored-path model,
  index skip-scan listing, ACL filter shape, and query rules under row-level security.

## Future work

- Spec 3: the FUSE mount (`mindmount mount`) on `mindmount-client`.
- Webhooks over the change log (the change feed, `GET /v1/feed`, serves mounts, with a
  snapshot as its cursor).
- Grep inside blob-stored text, with a size cap.
- Presigned and resumable (tus) uploads.
- GCS and Azure `BlobStore` implementations.
- A history view in the mount; `at` on `/v1/tree`; search over old versions.
- Source ACLs (for example, mirrored Drive permissions) intersected with the native ACL.
- Moving nodes by `external_key` inside a batch (a `moves[]` section reusing the move
  implementation).
- Listing in name order straight from the index: index a sort key in which `/` sorts
  lowest (for example `translate(path, '/', E'\x01')`, with control characters banned
  from names). It would replace the missed-folder probe, at the cost of changing the path
  index's key.
- Indexes whose operators are not leakproof (trigram for grep, for example): read queries
  can go through a per-tenant view (`WHERE tenant_id = mindmount_current_tenant()`, not
  `security_barrier`) where the planner may use them, while row-level security keeps
  guarding writes on the base tables. This is safe only because the server writes every
  SQL statement itself.
- Richer history semantics: whether a reader keeps seeing history they could read at the
  time after losing access.
