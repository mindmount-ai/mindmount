# agent-fs Server v1 — Design

**Date:** 2026-10-23
**Branch:** `worktree-agent-fs` (from `main`)
**Status:** Draft — awaiting review
**Related:** spec 3 (FUSE mount, `agent-fs mount`) follows in the same branch. Integrating a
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

`agent-fs` is a new, standalone, multi-tenant file service. It owns file storage
and enforces every rule behind one HTTP API.

## Goals

- A multi-tenant file service. Tenants are fully isolated from each other.
- Files, implicit folders, and admin-managed links to files and folders.
- Text files stored inline in Postgres up to a size limit; larger or binary files in
  S3-compatible object storage, deduplicated by content hash.
- Streaming upload and download with bounded server memory, whatever the file size.
- Per-folder and per-file ACLs for users, groups, and the whole tenant, enforced inside
  every query (read, list, tree, glob, grep, history).
- A full audit log of every change in every folder. Kept previous versions only in folders
  configured for them.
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
- Rate limiting. That belongs to the gateway in front of `agent-fs`.
- Executable bits, `chmod`, hard links, extended attributes.

## Architecture

### Repository layout

`apps/agent-fs` is a self-contained Cargo workspace. It imports nothing from the rest of
the repository, so it can move to its own repository unchanged.

```
apps/agent-fs/
├── crates/
│   ├── agent-fs-proto/    # API types, error codes, normalized Path type (shared)
│   ├── agent-fs-server/   # axum HTTP server: auth, tenancy, store, ACL, links, blobs, audit, search
│   ├── agent-fs-client/   # async Rust client library (streaming up/down, ETags)
│   └── agent-fs-cli/      # the `agent-fs` binary
├── migrations/            # sqlx migrations, embedded in the binary
├── docker-compose.yml     # postgres + adobe/s3mock + agent-fs
└── README.md
```

### The `agent-fs` binary

| Subcommand | Purpose |
|---|---|
| `serve` | Run the API server and its background jobs |
| `migrate` | Apply database migrations (`--s3-lifecycle` also sets the bucket's abort-incomplete-multipart rule) |
| `keys generate` | Write a development signing key pair |
| `token mint` | Sign a development JWT (`--tenant --sub --groups --scope --paths --ttl`) |
| `ls`, `cat`, `put`, `mv`, `rm`, `grep`, `glob`, `log` | Thin CLI over `agent-fs-client`, for testing and scripts |

`mount` is added by spec 3, behind a cargo feature, on top of `agent-fs-client`.

### Dependencies

- **PostgreSQL 16+, no extensions.** Runs on RDS, Cloud SQL, or stock Postgres.
- **S3-compatible object storage** (AWS S3, R2, s3mock), accessed through the `object_store`
  crate behind a `BlobStore` trait.
- **No other services.** No Redis, no queue.

### Server properties

- Stateless; scales horizontally. State lives in Postgres and object storage.
- Configured by `agent-fs.toml`, overridden by `AGENT_FS_*` environment variables.
- `tracing` with an OpenTelemetry (OTLP) exporter; Prometheus metrics at `/metrics`, on its own listener (`metrics_listen_addr`).

### Request flow

```
HTTP → auth layer (JWT | open mode) → Caller{tenant, principal, groups, scopes, paths}
     → handler → Resolver (path + links → physical node, ACL carrier, version policy)
     → AccessCheck (ACL ∩ scopes ∩ paths)
     → Store (Postgres transaction, SET LOCAL agent_fs.tenant) + BlobStore (S3)
     → AuditLog (+ a kept version if the subtree has versions on), same transaction
```

A committed change always has its audit row: both are written in the same transaction.

## Identity and authentication

### JWT mode (default, `AGENT_FS_AUTH_MODE=jwt`)

`agent-fs` stores no users. It trusts JWTs signed by configured issuers. This is the same
model as PostgREST, Supabase Storage, Hasura, and the Kubernetes API server.

```toml
[[auth.issuers]]
issuer   = "https://app.example.com"
audience = "agent-fs"
jwks_url = "https://app.example.com/.well-known/jwks.json"   # refreshed periodically
# or: public_key_file = "/etc/agent-fs/issuer.pub"
```

**Required claims:**

```json
{
  "iss": "https://app.example.com",
  "aud": "agent-fs",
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
| `fs:admin` | Manage links, anchors, ACL entries, version settings and tenant settings. Bypasses the ACL, but not the token's `paths` restriction. Tenant settings apply to every path, so they need a token whose `paths` cover `/` (or no `paths`). |

**Validation rules:**

- Signature, `iss`, `aud` and `exp` are required, with 60 s of clock skew allowed. `nbf`,
  when present, is checked with the same skew.
- Allowed algorithms: EdDSA, ES256, RS256. ES256 keys must be on P-256. `none` is always rejected. HS256 is accepted
  only when explicitly configured.
- The `Authorization` scheme is matched ignoring case; a 401 carries `WWW-Authenticate: Bearer`.
- Keys rotate by `kid` through the key set. Revocation relies on short lifetimes
  (5–15 minutes recommended); there is no server-side token state.

### Open mode (`AGENT_FS_AUTH_MODE=none`)

- **Tenant:** taken from the `X-Agent-Fs-Tenant` header, or `default` when the header is absent.
- **Caller:**
  - With no identity header, the request runs as **root**: admin scope, no ACL checks.
  - The optional headers `X-Agent-Fs-Principal`, `X-Agent-Fs-Groups` and
    `X-Agent-Fs-Scope` make the request behave exactly like a JWT with those claims.
    Tests use this to exercise the ACL.
- **Safety:** the server logs a prominent warning at startup, and `/health` reports `auth_mode: none`.

Both modes produce the same `Caller`. Nothing past the auth layer knows which mode is on.

### Tenants

Tenant IDs in tokens are opaque strings. The first valid request for an unknown tenant
creates it. Creating a tenant also creates its root anchor `/` with the ACL entry
`tenant:* read+write`. Integrators tighten it through the admin API.

## Data model

`tenants` is a small lookup table with no row-level security; the server maps the token's
tenant to its UUID before it sets `agent_fs.tenant`. All other tables are
`PARTITION BY HASH (tenant_id)` with 32 partitions, and every
index leads with `tenant_id`. Row-level security filters on
`tenant_id = current_setting('agent_fs.tenant')::uuid`. The server connects as a role
that does not own the tables, so row-level security applies to it.

### `tenants`

```sql
CREATE TABLE tenants (
    id           UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    external_id  TEXT NOT NULL UNIQUE,
    settings     JSONB NOT NULL DEFAULT '{}',   -- inline_text_max_bytes, version retention
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
```

### `nodes`

One row per file, link, or anchor. Folders are implicit: a folder exists while a path
under it exists. Explicit `dir` rows, called **anchors**, exist only to carry ACL
entries, version settings, or to be link targets.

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
    content        TEXT,              -- file: inline UTF-8 text of the current version
    current_version_id UUID,          -- file: its current row in versions
    content_sha256 BYTEA,             -- file: hash of the current content, inline or blob
    size_bytes     BIGINT,            -- file: exact byte size
    media_type     TEXT,
    version        BIGINT NOT NULL DEFAULT 1,
    snapshots      BOOLEAN,           -- anchor: version policy for the subtree; NULL = inherit
    metadata       JSONB NOT NULL DEFAULT '{}',   -- opaque to agent-fs
    created_by     TEXT NOT NULL,
    modified_by    TEXT NOT NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    modified_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, id),
    FOREIGN KEY (tenant_id, target_id)   REFERENCES nodes (tenant_id, id) ON DELETE CASCADE,
    FOREIGN KEY (tenant_id, acl_node_id) REFERENCES nodes (tenant_id, id),
    CHECK (kind <> 'file' OR (target_id IS NULL AND traverse IS NULL AND snapshots IS NULL
           AND content_sha256 IS NOT NULL AND size_bytes IS NOT NULL
           AND current_version_id IS NOT NULL)),
    CHECK (kind <> 'link' OR (target_id IS NOT NULL AND traverse IS NOT NULL AND snapshots IS NULL
           AND content IS NULL AND current_version_id IS NULL)),
    CHECK (kind <> 'dir'  OR (target_id IS NULL AND traverse IS NULL
           AND content IS NULL AND current_version_id IS NULL))
) PARTITION BY HASH (tenant_id);

CREATE UNIQUE INDEX ON nodes (tenant_id, path)
    INCLUDE (acl_node_id, kind, size_bytes, modified_at, version);   -- stat answered from the index
CREATE INDEX ON nodes (tenant_id, path) WHERE kind = 'link';
CREATE INDEX ON nodes (tenant_id, name, path);                       -- basename glob
CREATE INDEX ON nodes (tenant_id, target_id) WHERE target_id IS NOT NULL;
CREATE UNIQUE INDEX ON nodes (tenant_id, external_key) WHERE external_key IS NOT NULL;
```

There is deliberately no `(tenant_id, acl_node_id)` index. The VFS benchmarks showed it
leads the planner into slow plans.

### `versions`

One row per file version that exists: every file has a current row, and an overwrite keeps
the previous one only when the folder's version policy says so. The row **owns** the
content's S3 object, so nothing counts references.

```sql
CREATE TABLE versions (
    tenant_id       UUID NOT NULL,
    id              UUID NOT NULL DEFAULT gen_random_uuid(),
    node_id         UUID NOT NULL,
    change_id       BIGINT NOT NULL,   -- the change that made this version
    acl_node_id     UUID NOT NULL,     -- carrier at that change (same as the change row)
    object_key      TEXT,              -- blob version: {prefix}/tenants/{tenant_id}/blobs/{uuid}
    content         TEXT,              -- inline text, only once the version is not current
    content_sha256  BYTEA NOT NULL,
    size_bytes      BIGINT NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    superseded_at   TIMESTAMPTZ,       -- NULL while current; set when an overwrite keeps it
    PRIMARY KEY (tenant_id, id),
    CHECK (object_key IS NULL OR content IS NULL)
) PARTITION BY HASH (tenant_id);

CREATE UNIQUE INDEX ON versions (tenant_id, object_key) WHERE object_key IS NOT NULL;
CREATE INDEX ON versions (tenant_id, node_id, change_id DESC);
CREATE UNIQUE INDEX ON versions (tenant_id, change_id);
CREATE INDEX versions_kept ON versions (tenant_id, node_id, change_id DESC)
    WHERE superseded_at IS NOT NULL;
```

`nodes.current_version_id` points at the current row. Inline text has one home at a time: on
the node while the version is current, and moved into the version row by the statement that
keeps it, so the read path (`stat`, `list`, `glob`, `grep`, inline read, `edit`) needs no join
and a blob read joins `versions` once by primary key. The object key is random, chosen
before the upload starts because the hash is known only when it ends; `content_sha256` is
the integrity field, not a key. Nothing is deduplicated: two files with equal content own two
objects.

### `object_uploads`

```sql
CREATE TABLE object_uploads (
    tenant_id     UUID NOT NULL,
    object_key    TEXT NOT NULL,
    started_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    heartbeat_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, object_key)
) PARTITION BY HASH (tenant_id);
```

The key of an upload in flight, inserted before its first byte and refreshed by a heartbeat
while it runs. It is why the server never lists the bucket to find stray objects.

### `object_deletes`

```sql
CREATE TABLE object_deletes (
    tenant_id        UUID NOT NULL,
    object_key       TEXT NOT NULL,
    enqueued_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    delete_after     TIMESTAMPTZ NOT NULL,   -- release + jobs.object_delete_grace_secs
    attempts         INTEGER NOT NULL DEFAULT 0,
    next_attempt_at  TIMESTAMPTZ NOT NULL,   -- at first delete_after; later the backoff
    last_error       TEXT,
    PRIMARY KEY (tenant_id, object_key)
) PARTITION BY HASH (tenant_id);

CREATE INDEX ON object_deletes (tenant_id, next_attempt_at);
```

Released keys, waiting for the worker in "Blob lifecycle". All three object tables are
partitioned and row-level secured like `nodes`.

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
    id             BIGINT NOT NULL DEFAULT nextval('changes_id_seq'),  -- a sequence: PG16 has no identity on partitioned tables
    operation_id   UUID NOT NULL,      -- groups rows of one request (e.g. a folder move)
    node_id        UUID NOT NULL,
    op             TEXT NOT NULL CHECK (op IN ('create','write','edit','move','delete',
                                               'link','unlink','acl','policy','restore',
                                               'metadata')),
    path           TEXT COLLATE "C" NOT NULL,
    old_path       TEXT COLLATE "C",
    acl_node_id     UUID NOT NULL,     -- carrier of `path` at the time of the change
    old_acl_node_id UUID,              -- move: carrier of `old_path` before the move; acl: the previous carrier
    content_sha256 BYTEA,
    size_bytes     BIGINT,
    actor          TEXT NOT NULL,
    context        JSONB,              -- from X-Agent-Fs-Context
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, id)
) PARTITION BY HASH (tenant_id);

CREATE INDEX ON changes (tenant_id, path, id DESC);
CREATE INDEX ON changes (tenant_id, old_path, id DESC) WHERE old_path IS NOT NULL;
CREATE INDEX ON changes (tenant_id, node_id, id DESC);
```

`operation_id` is for display only. Every row stands alone, so a future undo never
depends on grouping. TigerFS (ADR-017) dropped batch grouping for exactly this reason.

The recorded carriers are not foreign keys: history outlives the nodes and anchors it
describes. "History access" defines how they are used.

### Version policy

The anchor policy keeps its name, `snapshots`, but means "keep non-current versions". It is
resolved from the nearest anchor with a non-null value; the root has none, so versions are
off by default.

- **Off:** an overwrite deletes the previous version (its object is queued).
- **On:** an overwrite keeps the previous version, up to `snapshot_keep_last` (default 20)
  non-current versions per file, for `snapshot_retention_days` (default 90), both tenant
  settings. Retention (below) deletes the older ones. The retention age counts from when a
  version was written (`created_at`), not from when it stopped being current. The current
  version is never pruned.

Each kept version is a full copy. Under a folder that tools rewrite in place, a file can hold
up to `snapshot_keep_last` full copies for the retention period; that is the real cost of
turning versions on.

### Invariants

The service enforces these in code, under the write locks described in "Writes", and
tests cover each one:

1. No link targets another link. Creating a link to a link resolves to the final target.
2. No file is an ancestor of another node.
3. A link cannot target one of its own ancestors.
4. Creating or removing links and anchors, and changing ACL entries or version settings,
   require `fs:admin`. A writer may still move or delete a folder that contains links or
   anchors when it can write every carrier in it: those operations never widen access,
   because a link grants nothing beyond its target's ACL and a moved carrier keeps its
   entries.
5. Every file has a current version row, plus `content_sha256` and `size_bytes`. Its content
   is the node's inline `content`, or the current version's `object_key`, never both.
6. Every node's `acl_node_id` is its nearest carrier: itself if it is a carrier, otherwise
   the deepest carrier among its ancestors. Creation, moves, and ACL changes keep this
   true (see "Writes", "Move", "ACL changes").
7. Every object key is in exactly one of `versions`, `object_uploads` and `object_deletes`,
   and an object named by `versions` exists in storage (see "Blob lifecycle"). Only one SQL
   fragment deletes version rows, and it queues the row's key in the same statement.

## API

All endpoints are under `/v1`. The tenant always comes from the caller, never from the URL.

### Conventions

- **Paths:**
  - Absolute and normalized. Not allowed: `.` or `..`, empty segments, NUL bytes, or a
    trailing slash on a file.
  - Each segment is at most 255 bytes; the whole path at most 4,096 bytes.
  - In URLs, each segment is percent-encoded UTF-8 and the server decodes exactly once,
    from the raw request URI. An encoded `/` (`%2F`) inside a segment is `invalid_path`.
    The client library and CLI encode automatically.
- **Version tags:**
  - `ETag: "{node_id}:{version}"` on every file response.
  - Writes accept `If-Match` (reject if the file changed since it was read) or
    `If-None-Match: *` (create only), never both; any other `If-None-Match` is `400`.
  - Reads accept `If-None-Match` with one tag, a list, weak tags or `*`, and return `304` when
    any names the current version.
- **Request headers:**
  - `X-Agent-Fs-Context`: base64 of UTF-8 JSON, at most 1 KB. Stored on the request's audit rows.
  - `X-Agent-Fs-Metadata`: base64 of UTF-8 JSON, at most 4 KB. Stored in `nodes.metadata`.
    Larger metadata goes through `PATCH /v1/metadata`.
  - `X-Agent-Fs-External-Key`: optional; sets `nodes.external_key`.
- **Errors:** JSON `{ "code", "message", "path", "request_id" }` (see "Errors").
- **OpenAPI** is generated with `utoipa` and served at `/v1/openapi.json`. `/health` sits
  outside `/v1`; `/metrics` is served on its own listener (`metrics_listen_addr`), not on the API port.

### Files (`fs:read`, `fs:write`)

| Endpoint | Behaviour |
|---|---|
| `GET /v1/files/{*path}` | Stream the content. Supports `Range`. `?at_change={id}` reads a version. `?redirect=presigned` returns `302` to a short-lived S3 URL (blob files only). |
| `HEAD /v1/files/{*path}` | Metadata in headers only. |
| `PUT /v1/files/{*path}` | The raw request body is the file content (not form-encoded). `Content-Type` sets `media_type`. Optional `Content-Length` (early `too_large`) and `Content-Digest: sha-256=…` (integrity check). Returns metadata and the new ETag. |
| `DELETE /v1/files/{*path}` | Delete one file. Accepts `If-Match`. |
| `POST /v1/edit` | `{path, old, new, replace_all, if_version}`: atomic replacement on the server. |
| `POST /v1/move` | `{from, to, overwrite}` for a file or a whole folder. Answers `too_large` when the subtree has more than `limits.max_subtree_nodes` nodes. |
| `POST /v1/delete-folder` | `{path}`: delete every node under the path. All or nothing. Answers `too_large` when the subtree has more than `limits.max_subtree_nodes` nodes. |
| `PATCH /v1/metadata` | `{path, metadata, if_version}`: replace `nodes.metadata` of the file at `path`, following links like a write. Bumps the version and writes a `metadata` audit row. |
| `GET /v1/stat?path=` | JSON metadata: kind, size, media type, version, `created_*`/`modified_*`, `can_write`, `acl_id`, link target and `traverse`. When the last segment is a link, it describes the link itself (like `lstat`); stat the target path for the target. |
| `GET /v1/list?path=&cursor=&limit=` | Folder children with full metadata, one level, sorted by name, cursor-paged. |
| `POST /v1/read-batch` | `{paths[]}` or `{prefix, max_bytes}`: streams newline-delimited JSON of `{path, meta, content}`. Blob files return metadata only. A folder among `paths` gives that item `is_a_directory`. The budget counts each line's serialized size (content, path and a fixed per-entry overhead), and prefix mode also stops at the batch path limit; either ends the response with `complete: false`. |
| `POST /v1/write-batch` | `{items: [{path, content, media_type, external_key, metadata, if_version}]}`: one transaction for up to 1,000 items. `content` is UTF-8 text without NUL characters, within the inline limit; larger or binary files go through `PUT`. |
| `POST /v1/lookup` | `{node_ids[]}` or `{external_keys[]}`: paths and metadata for the nodes the caller can read. |

### Search (`fs:read`)

| Endpoint | Behaviour |
|---|---|
| `GET /v1/tree?path=&depth=&per_dir=&limit=` | Tree view. Defaults: depth 3, 20 entries per folder plus a "more" marker, 500 total. |
| `POST /v1/glob` | `{path, pattern, limit}`: sorted virtual paths. |
| `POST /v1/grep` | `{path, pattern, fixed, case_insensitive, include_glob, output: files\|lines\|count, context_lines, limit}`: streamed results with a final summary (`complete`, `truncated_reason`, `skipped_blob_files`). |

### History (`fs:read`; `restore` needs `fs:write`)

Every endpoint here follows "History access".

| Endpoint | Behaviour |
|---|---|
| `GET /v1/changes?path=&recursive=&since=&until=&actor=&op=&cursor=&limit=` | Audit rows for a file, or a folder and everything under it. Matches `path` and `old_path`, so moves into and out of the folder appear. Newest first. |
| `GET /v1/versions?path=` or `?node_id=` | The current version of a file and its kept versions. A deleted file has none: its versions go with it. Versions whose recorded path is outside the token's `paths` are never returned; by `node_id` a page scans past them, so a node with none visible answers like an unknown id (404, or an empty last page when a `cursor` is given). Paged: `limit` (default 100, at most 1000) and `cursor` (versions older than that change id); the answer's `next_cursor` continues. |
| `POST /v1/restore` | `{change_id, path, if_version}` (`fs:write`): copies a version's content server-side into a new object (or copies its inline text) and makes it the current version of `path` as a new change (`op = restore`). `path` defaults to the file's current path. Refused above 5 GiB until multipart copy (`L1`). |

### Admin (`fs:admin`)

| Endpoint | Behaviour |
|---|---|
| `POST /v1/links` | `{path, target, traverse}`: create a file or folder link. Missing folder targets become anchors. |
| `DELETE /v1/links?path=` | Remove a link. The target is unaffected. |
| `PUT /v1/anchors` | `{path, snapshots}`: create an anchor, or set its version policy. |
| `DELETE /v1/anchors?path=` | Remove an anchor. Its ACL entries are removed and its inheriting nodes fall back to the parent's carrier (see "ACL changes"). Rejected while links target it. |
| `PUT /v1/acl` | `{path, entries[]}`: replace the explicit entries at a path, creating the carrier if needed (see "ACL changes"). A file path makes the file its own carrier. |
| `DELETE /v1/acl?path=` | Stop the path being a carrier: its nodes inherit again. An anchor that has no version policy and no link pointing at it is removed. |
| `GET /v1/acl?path=` | The explicit and effective entries. |
| `GET /v1/acl/readable-ids` | The caller's readable ACL carrier IDs, for integrators that filter their own derived data. Available with `fs:read`. `all: true` only for an ACL-bypassing token without a `paths` restriction. A restricted token gets only carriers on the way to or inside its prefixes, plus its `paths`, which integrators must also apply. |
| `PUT /v1/tenant/settings` | Inline text limit and version retention. `GET` and `PUT` answer with an `ETag` (`"settings-<16 hex>"`, from a hash of the settings); a `PUT` with `If-Match` stores only while the settings still have that tag, compared and swapped in one `UPDATE`, `412 version_conflict` otherwise. Without `If-Match` it replaces them. |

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
   - the nearest anchor with a version policy.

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

1. **Inline or blob.** The server reads up to the tenant's inline limit (default 256 KB).
   If the stream ends there and the bytes are valid UTF-8 without a NUL byte, the file is
   stored inline (Postgres `TEXT` cannot hold NUL).
   Otherwise it starts an S3 multipart upload, sends the buffered prefix, and keeps
   streaming.
2. **Hash while uploading.** Every chunk updates an incremental SHA-256 and fills an
   8 MiB part buffer, which is sent to S3 and freed once S3 accepts it. At most two parts
   are in flight.
3. **Bounded memory.** About 16 MiB per upload. A server-wide semaphore caps concurrent
   large uploads (default 32); further uploads wait. `max_file_bytes` is checked as bytes
   arrive.
4. **Complete.** Complete the multipart upload, finalize the hash, and check
   `Content-Digest` if it was sent (on mismatch: abort with `invalid_request`).
5. **Commit.** The write transaction inserts the version row that owns the object and
   deletes its `object_uploads` row, so the key moves from one table to the other in one
   commit ("Blob lifecycle").
6. **Failure or disconnect.** Abort the multipart upload and queue the key at once. As a
   safety net, a bucket lifecycle rule aborts incomplete uploads after one day, and a
   pending row whose heartbeat stopped is moved to the delete queue by the stale-upload job.

### Blob lifecycle

Every file version owns one object, and the object has exactly one record at any commit:

1. **Pending.** Before its first byte, an upload inserts `object_uploads (key)` and
   refreshes `heartbeat_at` every 60 s while it runs.
2. **Owned.** The write transaction inserts the version row and deletes the pending row.
3. **Released.** The statement that deletes a version row (overwrite without kept versions,
   retention, file or folder delete, overwrite by move) inserts its key in `object_deletes`
   with `delete_after = now() + jobs.object_delete_grace_secs`. The grace counts from the
   release, so a read or presigned URL in flight keeps its object (`jobs.object_delete_grace_secs`
   is at least `limits.presign_ttl_secs`, checked at startup). The grace is also the only
   guard for a long blob `GET` stream or append read that runs past it after its version was
   released: such a read fails once the worker deletes the object.
4. **Deleted.** The worker deletes the object once due and removes the row.

An upload refused with a 4xx, or that fails or is aborted, queues its key at once. After a
5xx the row is left alone: the commit may have succeeded and removed it, otherwise the
heartbeat stops and the row goes stale. An upload whose heartbeat finds its pending row gone
(the stale-upload pass took it) is stopped and aborted with a 503, since its key may already
be queued. Nothing lists the bucket and nothing infers what is still in use.

**Worker** (background, per tenant, in tenant transactions so row-level security applies).
It locks due rows (`next_attempt_at <= now()`) with `FOR UPDATE SKIP LOCKED`, sends one
`DeleteObjects` call per 1,000 keys, and removes the rows of the keys that were deleted (or
already gone). A key that failed backs off 1 s, doubling to 1 h, and its row is never dropped.
The S3 call runs while the batch's rows are locked in one transaction, so an
operator-set `idle_in_transaction_session_timeout` must exceed a `DeleteObjects` call.

**Stale uploads.** A pending row with no heartbeat for `jobs.upload_stale_after_secs` (900,
at least three heartbeats) moves to the delete queue, a grace later.

**Metrics** (published by the instance that ran the last jobs pass; an instance that loses
the leader lock keeps its last values, so aggregate with `max`, not `sum`):
`agent_fs_object_deletes_pending`, `agent_fs_object_deletes_oldest_due_seconds` (0 when none
is due) and `agent_fs_object_deletes_failing` (rows past 10 attempts, each also logged once as
a warning).

Downloads stream from S3 chunk by chunk, with `Range` support, and are never buffered in
full.

### Writes (`PUT`, `write-batch`)

1. Content is stored first, outside any transaction: inline buffer or S3. The transaction
   only touches metadata.
2. The transaction:
   - resolves the path to its physical path;
   - takes advisory locks on the **physical** path (see below);
   - resolves again under the locks. If the physical path changed (a link or an ancestor
     moved in between), the transaction rolls back and retries, up to 3 times, then
     returns `unavailable`;
   - locks the node row (`SELECT … FOR UPDATE`) or confirms it is absent;
   - checks `If-Match` / `If-None-Match`;
   - rejects writing a file at a path that has nodes under it (`is_a_directory`);
   - if the content is a blob, inserts its version row and deletes its pending row
     (see "Blob lifecycle");
   - inserts the node with the inherited `acl_node_id`, or updates it **keeping its
     existing `acl_node_id`** (a file that is its own carrier stays one); `version + 1`;
     the previous version is kept (marked superseded, its inline text moved into it) or
     deleted and queued, as the version policy says; the new version becomes current;
   - writes the audit row (`create` or `write`) with the node's carrier;
   - commits.
3. **Locks.** Shared locks on every ancestor of the physical path, an exclusive lock on
   the physical path itself, taken in sorted order. They serialize "create file `/a`"
   against "create `/a/b`" (invariant 2), and a write against a move, delete, or ACL
   change of any folder above it. Locking the virtual path is not needed: the data and
   the access check both live at the physical path, and a link removed after resolution
   does not change where the write lands.
4. **Parents are implicit.** No rows are created for parent folders.
5. **`write-batch`** does the same for all items in one transaction: one grouped resolver
   query, locks for every item's physical path in one sorted pass, one `UPDATE` for
   existing files and one `INSERT` for new ones, one audit insert.
   - **All or nothing.** If any item fails, nothing is written and the error names the
     failing item's index, so a sync job can drop or fix it and retry.
   - **`external_key`** upserts at the same path only. If the key already belongs to a
     node at a different path, the item fails with `external_key_conflict`; the client
     moves the node with `/v1/move` first. Moving by key inside a batch is future work.
6. **`media_type`** comes from `Content-Type`, or is guessed from the extension.

### Edit

1. Lock the row and check `if_version`.
2. The file must be text: inline, or a text blob of at most 5 MB, which is fetched,
   edited and stored again.
3. `old` must occur exactly once unless `replace_all` is set. Zero occurrences, or
   several without `replace_all`, gives `invalid_request`.
   - The result's size is computed before replacing anything; above the edit limit (5 MB, the
     same as for blob-stored text) the error is `too_large`, so a `replace_all` cannot exhaust memory.
   - `new` must not contain NUL.
4. Bump the version, write the `edit` audit row and keep the previous version if the policy says so,
   all in one transaction.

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
  node. Otherwise the error is `forbidden` and nothing moves.
- **Rejected:**
  - a folder moved into itself;
  - an existing destination, unless `overwrite` is set (file onto file only);
  - a folder move whose rebased descendant paths would exceed the path limits;
  - a move that would leave a link targeting one of its own ancestors.
- **Overwrite** replaces the destination like a Unix rename: the destination file is
  deleted, and its ACL goes with it if it was its own carrier. The moved file then takes
  the destination folder's carrier, unless it is its own carrier.
- **Links** reference targets by ID, so links into the moved subtree keep working.
- **Locks:** exclusive advisory locks on the physical `from` and `to`, shared locks on
  their ancestors, then resolve again under the locks as in "Writes". Writes inside the
  folder hold a shared lock on it as an ancestor, so a move and a concurrent write to the
  same folder are serialized.
- **Audit:** one `move` row per moved node, sharing an `operation_id`, recording both the
  new carrier (`acl_node_id`) and the old one (`old_acl_node_id`). No new versions. A move
  over an existing file deletes the overwritten file's versions.

### Delete

- **File:** delete the row and all of its versions (their objects are queued), and write a
  `delete` audit row with the last content hash. A deleted file can no longer be listed or
  restored.
- **Folder:** all or nothing, like a move. It needs write access on every carrier in the
  subtree, including anchors (see invariant 4), and deletes every version of every file in it. It takes an exclusive advisory lock on the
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
- **Audit.** One `acl` row on the carrier for each change, recording the actor and the new
  entries in `context`.

The root anchor `/` is always a carrier. Its entries can be replaced but it cannot be
removed.

### History access

Audit rows outlive the nodes they describe, and versions are authorized by the
carrier recorded on the row, checked against that carrier's **current** entries. Revoking
access to a folder also hides its history.

- **A row is visible** when the caller can read its `acl_node_id` **and**, if the node
  still exists, the node's current carrier. The second condition makes a folder restricted
  later (by becoming a new carrier) also hide history written before the restriction. If
  the recorded carrier no longer exists, the row is visible to `fs:admin` only.
- **Move rows** are visible when the caller can read either side. The side the caller
  cannot read is redacted: the path is returned as `null` with `"redacted": true`. A
  move into a restricted folder therefore shows that a file left, not where it went.
- **`acl` and `policy` rows** are visible to `fs:admin` only.
  A `policy` row's context says what happened to the anchor: `snapshots` for a set,
  `created_for_link` or `created_for_acl` for an anchor created by a link or an ACL,
  `deleted` for a removal.
- **Versions** are bound to a node, not a path:
  - `GET /v1/files/{path}?at_change={id}` succeeds only if `id` is a version of the node
    currently at `path`. Otherwise the answer is `not_found`, even if the path once held a
    different file.
  - Deleting a file deletes its versions, so a deleted file's versions can no longer be
    listed or read; `/v1/versions?node_id=` is authorized by each version's recorded carrier.
- **Restore** needs read access to the version (by its recorded carrier) and write access at
  the destination path. It copies the version's object server-side into a new object, which
  the new current version owns, so it shares nothing with the source and no bytes pass
  through the server. The source version is read in the transaction, so a retention pass
  that deletes it in between only queues its object, which the grace keeps until the copy
  has been made. Restoring a deleted file is not possible: its versions are gone.
- **`paths` applies to history too.** A version or restore source whose
  recorded path is outside the token's `paths` is `not_found`, for `fs:admin` as well.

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
  - `regex-syntax` extracts the literals every match must contain. SQL keeps only
    candidate files containing them (`strpos(content, literal) > 0`, or a `lower(...)`
    comparison when case-insensitive), and Rust matches the candidates for the real
    result. The pre-filter never drops a true match, and only one regex engine decides.
  - A pattern with no required literal scans every inline file in scope, within the
    time and byte limits.
  - Blob-stored files are counted in `skipped_blob_files` and never read.
- **glob:**
  - The pattern's literal prefix becomes a path range.
  - `**/name.ext` patterns use the `(tenant_id, name, path)` index.
  - `globset` does the exact matching.
  - Results are sorted and capped.
- **Deadlines bound the database too.** Each search query runs with
  `SET LOCAL statement_timeout` set to the remaining time budget. A timeout ends the search
  with `truncated_reason: time` and the results found so far.
- **Case-insensitive pre-filter.** Literals are lowercased in ASCII, and the SQL side
  lowercases with `lower(translate(content, 'Kſ', 'ks'))`. The Kelvin sign and the long s
  are the only non-ASCII characters whose case folding is an ASCII letter, so the
  pre-filter never drops a match the Unicode-aware regex would find. A non-ASCII literal
  disables the pre-filter.
- **Index-usage rules** (learned from the VFS benchmarks under row-level security):
  - Compare indexed columns only to literals, parameters or scalar subqueries.
  - Never use `IN (SELECT …)` for the ACL filter.
  - `tenant_id` leads every predicate.

### Reads

- Resolve the path, check access, then serve.
- Read endpoints run in a `REPEATABLE READ READ ONLY` transaction, so the metadata, ETag
  and content of a response all come from one snapshot. Readers never take locks.
- Inline text is returned directly. A blob is streamed from S3, with `Range` support.
- Every response carries an `ETag`; `If-None-Match` returns `304`. A kept version's ETag
  is `"{node_id}:c{change_id}"` and honours `If-None-Match` the same way.
- Version reads (`?at_change=`) follow "History access".

## Errors

| HTTP | `code` | When |
|---|---|---|
| 400 | `invalid_path`, `invalid_request` | Bad path, bad regex or glob, `edit` text not found or ambiguous, digest mismatch, a malformed JSON body or query string, an unknown field in a request body, a request body idle past `limits.body_idle_timeout_secs` |
| 401 | `unauthenticated` | Missing, expired, or untrusted token |
| 403 | `forbidden` | Readable but not writable; missing scope; `paths` restriction; admin action without `fs:admin` |
| 404 | `not_found` | Missing, or not readable by the caller |
| 409 | `already_exists`, `not_a_directory`, `is_a_directory`, `link_loop`, `external_key_conflict` | Structural conflicts on readable paths; a batch item's `external_key` belongs to a node at another path, including when a concurrent batch claimed it first |
| 412 | `version_conflict` | `If-Match` or `if_version` mismatch |
| 413 | `too_large` | A size limit was exceeded, including a request body over its route's limit |
| 503 | `unavailable` | Postgres or S3 unreachable, no upload slot within `limits.upload_slot_wait_secs`, no buffered-body slot within `limits.buffered_body_wait_secs`; includes `Retry-After`; the buffered-body cap's 503 also carries `x-agent-fs-not-started: true` |

- Logs carry the `request_id` and never include tokens, content, or metadata values.
- A failed `write-batch` adds `item_index` to the error body, including for resolution
  errors (`link_loop`, `not_a_directory`) and for two items whose physical paths would
  make one file the ancestor of another (`is_a_directory`).
- Search returns partial results flagged `complete: false`, with `truncated_reason` set to
  `time`, `bytes`, `scopes` or `limit`, instead of failing.
- A failure partway through never leaves a partial file:
  - an S3 error aborts the upload before any database change;
  - a database error after the upload leaves the upload's `object_uploads` row (or, after a
    refusal, a queued key), which the delete queue turns into a deleted object.

## Limits

All limits are configurable. Defaults:

| Limit | Default |
|---|---|
| Max file size | 5 GiB |
| Inline text (per-tenant setting) | 256 KB |
| `edit` on a blob-stored text file | 5 MB |
| `write-batch` | 1,000 items, 50 MB, each item ≤ the inline limit |
| `read-batch` | 32 MB per response |
| `list` page | 1,000 |
| `tree` | depth ≤ 10, 20 per folder, 500 total |
| Nodes in a folder delete or move | 100,000 |
| `glob` results | 1,000 |
| `grep` | 1,000 matches; 50 scopes; 10 s; 200 MB scanned without a literal |
| Link hops when resolving / link depth when searching | 8 / 4 |
| Path / segment | 4,096 / 255 bytes |
| Metadata header / context header | 4 KB / 1 KB |
| Concurrent large uploads per instance | 32 |

## Background jobs

`serve` runs these on the one instance that holds a Postgres advisory lock:

- **Version retention** (`prune_versions`): per tenant settings, keeps the newest
  `snapshot_keep_last` non-current versions per file and deletes older ones once past
  `snapshot_retention_days`. It reads only the kept rows (`superseded_at IS NOT NULL`), never a
  current version. Each deleted row queues its object.
- **Stale uploads:** pending rows without a heartbeat for `jobs.upload_stale_after_secs`
  (default 900) move to the delete queue.
- **Delete queue:** the worker in "Blob lifecycle", with `jobs.object_delete_grace_secs`
  (default 3,600, at least `limits.presign_ttl_secs`).
- **Idempotency key expiry.**

There is no bucket listing and no sweep.

## Object storage

```rust
#[async_trait]
pub trait BlobStore: Send + Sync {
    async fn start_upload(&self, key: &BlobKey) -> Result<Box<dyn BlobUpload>, BlobError>;
    async fn get(&self, key: &BlobKey, range: Option<ByteRange>) -> Result<ByteStream, BlobError>;
    async fn head(&self, key: &BlobKey) -> Result<Option<BlobMeta>, BlobError>;
    /// One `DeleteObjects` call, at most 1,000 keys, one result per key.
    async fn delete_many(&self, keys: &[BlobKey]) -> Result<Vec<Result<(), BlobError>>, BlobError>;
    /// Server-side copy; the bytes never pass through this process.
    async fn copy(&self, from: &BlobKey, to: &BlobKey) -> Result<(), BlobError>;
    async fn presign_get(&self, key: &BlobKey, ttl: Duration) -> Result<String, BlobError>;
}
```

```toml
[blobs]
backend = "s3"                    # the only variant in v1
bucket = "agent-fs"
region = "us-east-1"
endpoint = "http://s3:9090"       # optional: s3mock, R2, …
force_path_style = true
# credentials: the standard AWS chain (env, IAM role / IRSA, profile); never in the file
```

`S3BlobStore` wraps `object_store`'s S3 client. GCS and Azure become new config variants
and implementations later. Local development and tests use `adobe/s3mock:4.7.0`, the
image the rest of the repository already uses. s3mock does not verify signatures, so
tests can assert that presigned URLs are produced, not that they expire.

## Testing

- **Unit tests:**
  - path normalization and percent-decoding;
  - glob-to-path-range conversion;
  - regex required-literal extraction;
  - ACL evaluation (nearest carrier, groups, `tenant:*`, scopes, `paths`);
  - JWT validation (issuer, audience, expiry, algorithm allow-list).
- **Integration tests** against Postgres 16 and s3mock in containers, covering every
  endpoint, plus these suites:
  - **Tenant isolation:** a token for tenant A reaches nothing of tenant B through any
    endpoint, including links, lookup, changes, versions, readable-ids and presigned URLs.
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
  - **Streaming:** peak RSS stays bounded while uploading 1 GiB; deduplication; abort on
    disconnect.
  - **Blob lifecycle:** after every write and delete test, each object key is in exactly one
    of `versions`, `object_uploads` and `object_deletes`; a write, a restore and a delete in
    any order never leave a committed version without its object; the worker backs off a
    failing key and never drops its row.
  - **Batch writes:** all or nothing with `item_index`; `external_key_conflict`; two items
    nesting through a link are rejected.
  - **Resource bounds:** `replace_all` growth, prefix read-batch over many empty files,
    grep over a file with many matching lines, and a search hitting its time budget all
    stay within their limits.
  - **Audit and versions:** an audit row for every change everywhere; non-current versions
    only where configured; moves visible through `old_path`; restore.
  - **History access:** revoked access hides history; move rows redact the unreadable
    side; `at_change` rejects versions of a previous file at the same path; a deleted
    file's versions are gone; `acl` rows admin only; a `paths`-restricted token
    (also `fs:admin`) cannot read, list or restore versions from outside its paths.
- **Query-plan tests:** `EXPLAIN` as the row-level-security role. Fail if stat, read,
  list, resolve or the change-log queries plan a full scan of `nodes` or `changes`.
- **Benchmark harness** (manual or scheduled, not CI): one tenant with 110k nodes plus
  noise tenants. Server-side targets:

  | Operation | Target |
  |---|---|
  | stat, inline read | p99 < 10 ms |
  | list, first page | < 5 ms |
  | literal grep over 110k files | < 500 ms |
  | 1,000-file `write-batch` | < 300 ms |

- **CI:** a GitHub workflow filtered to `apps/agent-fs/**` that runs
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

- Spec 3: the FUSE mount (`agent-fs mount`) on `agent-fs-client`.
- Change subscriptions or webhooks, using `changes.id` as the cursor.
- Grep inside blob-stored text, with a size cap.
- Presigned and resumable (tus) uploads.
- GCS and Azure `BlobStore` implementations.
- Undo built on the audit log and versions.
- Source ACLs (for example, mirrored Drive permissions) intersected with the native ACL.
- Moving nodes by `external_key` inside `write-batch` (a `moves[]` section reusing the
  move implementation), and per-item partial success for batches.
- Listing in name order straight from the index: index a sort key in which `/` sorts
  lowest (for example `translate(path, '/', E'\x01')`, with control characters banned
  from names). It would replace the missed-folder probe, at the cost of changing the path
  index's key.
- Indexes whose operators are not leakproof (trigram for grep, for example): read queries
  can go through a per-tenant view (`WHERE tenant_id = agent_fs_current_tenant()`, not
  `security_barrier`) where the planner may use them, while row-level security keeps
  guarding writes on the base tables. This is safe only because the server writes every
  SQL statement itself.
- Richer history semantics: whether a reader keeps seeing history they could read at the
  time after losing access, and "as of a date" queries.
