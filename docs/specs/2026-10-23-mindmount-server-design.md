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
  S3-compatible object storage, deduplicated by content hash.
- Streaming upload and download with bounded server memory, whatever the file size.
- Per-folder and per-file ACLs for users, groups, and the whole tenant, enforced inside
  every query (read, list, tree, glob, grep, history).
- A full audit log of every change in every folder. Content snapshots only in folders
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
- Rate limiting. That belongs to the gateway in front of `mindmount`.
- Executable bits, `chmod`, hard links, extended attributes.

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
| `migrate` | Apply database migrations (`--s3-lifecycle` also sets the bucket's abort-incomplete-multipart rule) |
| `keys generate` | Write a development signing key pair |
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

- Stateless; scales horizontally. State lives in Postgres and object storage. Several instances may
  share one database and one bucket (see "Background jobs" and the README's "Several instances").
- `/health` is liveness. `/ready` answers `200 {"status":"ready"}`, or
  `503 {"status":"shutting_down"}` once shutdown starts; it reads only the shutdown flag. On shutdown
  the instance keeps serving for `shutdown_drain_secs` (default 5) with `/ready` at 503 and
  `Connection: close` on every response, then stops.
- Configured by `mindmount.toml`, overridden by `MINDMOUNT_*` environment variables.
- `tracing` with an OpenTelemetry (OTLP) exporter; Prometheus metrics at `/metrics`, on its own listener (`metrics_listen_addr`).

### Request flow

```
HTTP → auth layer (JWT | open mode) → Caller{tenant, principal, groups, scopes, paths}
     → handler → Resolver (path + links → physical node, ACL carrier, snapshot policy)
     → AccessCheck (ACL ∩ scopes ∩ paths)
     → Store (Postgres transaction, SET LOCAL mindmount.tenant) + BlobStore (S3)
     → AuditLog (+ snapshot if the subtree has snapshots on), same transaction
```

A committed change always has its audit row: both are written in the same transaction.

## Identity and authentication

### JWT mode (default, `MINDMOUNT_AUTH_MODE=jwt`)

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
| `fs:admin` | Manage links, anchors, ACL entries, snapshot settings and tenant settings. Bypasses the ACL, but not the token's `paths` restriction. Tenant settings apply to every path, so they need a token whose `paths` cover `/` (or no `paths`). |

**Validation rules:**

- Signature, `iss`, `aud` and `exp` are required, with 60 s of clock skew allowed. `nbf`,
  when present, is checked with the same skew.
- Allowed algorithms: EdDSA, ES256, RS256. ES256 keys must be on P-256. `none` is always rejected. HS256 is accepted
  only when explicitly configured.
- The `Authorization` scheme is matched ignoring case; a 401 carries `WWW-Authenticate: Bearer`.
- Keys rotate by `kid` through the key set. Revocation relies on short lifetimes
  (5–15 minutes recommended); there is no server-side token state.

### Open mode (`MINDMOUNT_AUTH_MODE=none`)

- **Tenant:** taken from the `X-Mindmount-Tenant` header, or `default` when the header is absent.
- **Caller:**
  - With no identity header, the request runs as **root**: admin scope, no ACL checks.
  - The optional headers `X-Mindmount-Principal`, `X-Mindmount-Groups` and
    `X-Mindmount-Scope` make the request behave exactly like a JWT with those claims.
    Tests use this to exercise the ACL.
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
    settings     JSONB NOT NULL DEFAULT '{}',   -- inline_max_bytes, snapshot retention
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
```

### `nodes`

One row per file, link, or anchor. Folders are implicit: a folder exists while a path
under it exists. Explicit `dir` rows, called **anchors**, exist only to carry ACL
entries, snapshot settings, or to be link targets.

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
    blob_sha256    BYTEA,             -- file: blob in object storage (via blobs)
    content_sha256 BYTEA,             -- file: hash of the content, inline or blob
    size_bytes     BIGINT,            -- file: exact byte size
    media_type     TEXT,
    version        BIGINT NOT NULL DEFAULT 1,
    snapshots      BOOLEAN,           -- anchor: snapshot policy for the subtree; NULL = inherit
    metadata       JSONB NOT NULL DEFAULT '{}',   -- opaque to mindmount
    created_by     TEXT NOT NULL,
    modified_by    TEXT NOT NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    modified_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, id),
    FOREIGN KEY (tenant_id, target_id)   REFERENCES nodes (tenant_id, id) ON DELETE CASCADE,
    FOREIGN KEY (tenant_id, acl_node_id) REFERENCES nodes (tenant_id, id),
    FOREIGN KEY (tenant_id, blob_sha256) REFERENCES blobs (tenant_id, sha256),
    CONSTRAINT nodes_file_shape CHECK (kind <> 'file' OR (target_id IS NULL AND traverse IS NULL
           AND snapshots IS NULL AND content_sha256 IS NOT NULL AND size_bytes IS NOT NULL)),
    CONSTRAINT nodes_link_shape CHECK (kind <> 'link' OR (target_id IS NOT NULL
           AND traverse IS NOT NULL AND snapshots IS NULL)),
    CONSTRAINT nodes_dir_shape CHECK (kind <> 'dir' OR (target_id IS NULL AND traverse IS NULL)),
    CONSTRAINT nodes_file_has_content CHECK (kind <> 'file'
           OR (num_nonnulls(content_bytes, blob_sha256) <= 1
               AND num_nonnulls(content_text, content_bytes, blob_sha256) >= 1)),
    -- the one check text extraction drops, to keep extracted text beside the original bytes
    CONSTRAINT nodes_file_text_is_alone CHECK (kind <> 'file' OR content_text IS NULL
           OR num_nonnulls(content_bytes, blob_sha256) = 0),
    -- text that is the content has the file's size, so extracted text cannot pose as content
    CONSTRAINT nodes_text_content_matches_size CHECK (kind <> 'file'
           OR content_bytes IS NOT NULL OR blob_sha256 IS NOT NULL
           OR octet_length(content_text) = size_bytes),
    CONSTRAINT nodes_link_has_no_content CHECK (kind <> 'link'
           OR num_nonnulls(content_text, content_bytes, blob_sha256) = 0),
    CONSTRAINT nodes_dir_has_no_content CHECK (kind <> 'dir'
           OR num_nonnulls(content_text, content_bytes, blob_sha256) = 0)
) PARTITION BY HASH (tenant_id);

CREATE UNIQUE INDEX ON nodes (tenant_id, path)
    INCLUDE (acl_node_id, kind, size_bytes, modified_at, version);   -- stat answered from the index
CREATE INDEX ON nodes (tenant_id, path) WHERE kind = 'link';
CREATE INDEX ON nodes (tenant_id, name, path);                       -- basename glob
CREATE INDEX ON nodes (tenant_id, target_id) WHERE target_id IS NOT NULL;
CREATE UNIQUE INDEX ON nodes (tenant_id, external_key) WHERE external_key IS NOT NULL;
```

**Read rule.** A file's bytes are `content_bytes` if set, else the blob if `blob_sha256` is
set, else `content_text`. `content_text` is the file's searchable text: today the content of a
small text file, later also text extracted from a binary document. It is the content only
when `content_bytes` and `blob_sha256` are both `NULL`, and the checks
`nodes_file_has_content` and `nodes_text_content_matches_size` keep it so.

There is deliberately no `(tenant_id, acl_node_id)` index. The VFS benchmarks showed it
leads the planner into slow plans.

### `blobs`

```sql
CREATE TABLE blobs (
    tenant_id   UUID NOT NULL,
    sha256      BYTEA NOT NULL,
    object_key  TEXT NOT NULL,       -- {prefix}/tenants/{tenant_id}/blobs/{blob_uuid}
    size_bytes  BIGINT NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_used_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, sha256)
) PARTITION BY HASH (tenant_id);
```

The object key is a random UUID chosen before the upload starts, because the hash is
only known once the upload ends. Deduplication happens inside the write transaction,
under the protocol in "Blob lifecycle".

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
                                               'metadata')),
    path           TEXT COLLATE "C" NOT NULL,
    old_path       TEXT COLLATE "C",
    acl_node_id     UUID NOT NULL,     -- carrier of `path` at the time of the change
    old_acl_node_id UUID,              -- move: carrier of `old_path` before the move; acl: the previous carrier
    content_sha256 BYTEA,
    size_bytes     BIGINT,
    actor          TEXT NOT NULL,
    context        JSONB,              -- from X-Mindmount-Context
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

### `snapshots`

```sql
CREATE TABLE snapshots (
    tenant_id      UUID NOT NULL,
    change_id      BIGINT NOT NULL,
    node_id        UUID NOT NULL,
    acl_node_id    UUID NOT NULL,     -- carrier at snapshot time (same as the change row)
    content        BYTEA COMPRESSION lz4,   -- original bytes, text or binary
    blob_sha256    BYTEA,
    content_sha256 BYTEA NOT NULL,
    size_bytes     BIGINT NOT NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, change_id),
    FOREIGN KEY (tenant_id, blob_sha256) REFERENCES blobs (tenant_id, sha256),
    CHECK ((content IS NULL) <> (blob_sha256 IS NULL))
) PARTITION BY HASH (tenant_id);

CREATE INDEX ON snapshots (tenant_id, node_id, change_id DESC);
```

A snapshot is written for `create`, `write`, `edit` and `restore` when the nearest
anchor with a non-null `snapshots` value has it set to `true`. Retention is a tenant
setting: keep N days, and always keep the last M snapshots per file.

### Invariants

The service enforces these in code, under the write locks described in "Writes", and
tests cover each one:

1. No link targets another link. Creating a link to a link resolves to the final target.
2. No file is an ancestor of another node.
3. A link cannot target one of its own ancestors.
4. Creating or removing links and anchors, and changing ACL entries or snapshot settings,
   require `fs:admin`. A writer may still move or delete a folder that contains links or
   anchors when it can write every carrier in it: those operations never widen access,
   because a link grants nothing beyond its target's ACL and a moved carrier keeps its
   entries.
5. Every file has exactly one of `content` or `blob_sha256`, plus `content_sha256` and `size_bytes`.
6. Every node's `acl_node_id` is its nearest carrier: itself if it is a carrier, otherwise
   the deepest carrier among its ancestors. Creation, moves, and ACL changes keep this
   true (see "Writes", "Move", "ACL changes").
7. A blob referenced by a committed node or snapshot always has its object in storage
   (see "Blob lifecycle").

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
  - `X-Mindmount-Context`: base64 of UTF-8 JSON, at most 1 KB. Stored on the request's audit rows.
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
| `GET /v1/files/{*path}` | Stream the content. Supports `Range`. `?at_change={id}` reads a snapshot. `?redirect=presigned` returns `302` to a short-lived S3 URL (blob files only). |
| `HEAD /v1/files/{*path}` | Metadata in headers only. |
| `PUT /v1/files/{*path}` | The raw request body is the file content (not form-encoded). `Content-Type` sets `media_type`. Optional `Content-Length` (early `too_large`) and `Content-Digest: sha-256=…` (integrity check). Returns metadata and the new ETag. |
| `DELETE /v1/files/{*path}` | Delete one file. Accepts `If-Match`. |
| `POST /v1/edit` | `{path, old, new, replace_all, if_version}`: atomic replacement on the server. |
| `POST /v1/move` | `{from, to, overwrite}` for a file or a whole folder. Answers `too_large` when the subtree has more than `limits.max_subtree_nodes` nodes. |
| `POST /v1/delete-folder` | `{path}`: delete every node under the path. All or nothing. Answers `too_large` when the subtree has more than `limits.max_subtree_nodes` nodes. |
| `PATCH /v1/metadata` | `{path, metadata, if_version}`: replace `nodes.metadata` of the file at `path`, following links like a write. Bumps the version and writes a `metadata` audit row. |
| `GET /v1/stat?path=` | JSON metadata: kind, size, media type, version, `created_*`/`modified_*`, `can_write`, `acl_id`, link target and `traverse`. When the last segment is a link, it describes the link itself (like `lstat`); stat the target path for the target. A path with no link on it costs one statement (lookup and access together) in one short transaction; a path with a link resolves hop by hop. |
| `GET /v1/list?path=&cursor=&limit=` | Folder children with full metadata, one level, sorted by name, cursor-paged. |
| `POST /v1/read-batch` | `{paths[]}` or `{prefix, max_bytes}`: streams newline-delimited JSON of `{path, meta, content}`. Only text carries `content`: binary files and blob files return metadata only. A folder among `paths` gives that item `is_a_directory`. The budget counts each line's serialized size (content, path and a fixed per-entry overhead), and prefix mode also stops at the batch path limit; either ends the response with `complete: false`. |
| `POST /v1/batch` | `multipart/form-data`: a first part `items`, `{items: [{op: put, path, body, if_match, if_none_match, key, media_type, metadata, external_key} or {op: delete, path, if_match, key}]}`, then one `application/octet-stream` part per put, named as its item's `body`. One transaction for up to 1,000 items and 64 MiB of put bodies. Answers 200 with one result per item, in order, each what the single-file route would answer, and the tenant's `inline_max_bytes`. A put body over the inline limit is that item's `too_large`. |
| `POST /v1/lookup` | `{node_ids[]}` or `{external_keys[]}`: paths and metadata for the nodes the caller can read. |

### Search (`fs:read`)

| Endpoint | Behaviour |
|---|---|
| `GET /v1/tree?path=&depth=&per_dir=&limit=` | Tree view. Defaults: depth 3, 20 entries per folder plus a "more" marker, 500 total. |
| `POST /v1/glob` | `{path, pattern, limit}`: sorted virtual paths. |
| `POST /v1/grep` | `{path, pattern, fixed, case_insensitive, include_glob, output: files\|lines\|count, context_lines, limit}`: streamed results with a final summary (`complete`, `truncated_reason`, `skipped_files`). |

### History (`fs:read`; `restore` needs `fs:write`)

Every endpoint here follows "History access".

| Endpoint | Behaviour |
|---|---|
| `GET /v1/changes?path=&recursive=&since=&until=&actor=&op=&cursor=&limit=` | Audit rows for a file, or a folder and everything under it. Matches `path` and `old_path`, so moves into and out of the folder appear. Newest first. |
| `GET /v1/versions?path=` or `?node_id=` | The snapshots of a file. `node_id` reaches the versions of a deleted file. Snapshots whose recorded path is outside the token's `paths` are never returned; by `node_id` a page scans past them, so a node with none visible answers like an unknown id (404, or an empty last page when a `cursor` is given). Paged: `limit` (default 100, at most 1000) and `cursor` (versions older than that change id); the answer's `next_cursor` continues. |
| `POST /v1/restore` | `{change_id, path, if_version}` (`fs:write`): writes a snapshot's content to `path` as a new change (`op = restore`). `path` defaults to the file's current path; it is required when the file was deleted. |

### Admin (`fs:admin`)

| Endpoint | Behaviour |
|---|---|
| `POST /v1/links` | `{path, target, traverse}`: create a file or folder link. Missing folder targets become anchors. |
| `DELETE /v1/links?path=` | Remove a link. The target is unaffected. |
| `PUT /v1/anchors` | `{path, snapshots}`: create an anchor, or set its snapshot policy. |
| `DELETE /v1/anchors?path=` | Remove an anchor. Its ACL entries are removed and its inheriting nodes fall back to the parent's carrier (see "ACL changes"). Rejected while links target it. |
| `PUT /v1/acl` | `{path, entries[]}`: replace the explicit entries at a path, creating the carrier if needed (see "ACL changes"). A file path makes the file its own carrier. |
| `DELETE /v1/acl?path=` | Stop the path being a carrier: its nodes inherit again. An anchor that has no snapshot policy and no link pointing at it is removed. |
| `GET /v1/acl?path=` | The explicit and effective entries. |
| `GET /v1/acl/readable-ids` | The caller's readable ACL carrier IDs, for integrators that filter their own derived data. Available with `fs:read`. `all: true` only for an ACL-bypassing token without a `paths` restriction. A restricted token gets only carriers on the way to or inside its prefixes, plus its `paths`, which integrators must also apply. |
| `PUT /v1/tenant/settings` | Inline limit and snapshot retention. `GET` and `PUT` answer with an `ETag` (`"settings-<16 hex>"`, from a hash of the settings); a `PUT` with `If-Match` stores only while the settings still have that tag, compared and swapped in one `UPDATE`, `412 version_conflict` otherwise. Without `If-Match` it replaces them. |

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
   - the nearest anchor with a snapshot policy.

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
   If the stream ends there, the file is stored in Postgres (compressed by Postgres with
   lz4), whatever its content: valid UTF-8 without a NUL byte in `content_text`, anything
   else in `content_bytes`. Otherwise it starts an S3 multipart upload, sends the
   buffered prefix, and keeps streaming. Every write sets one of `content_text`,
   `content_bytes` and `blob_sha256` and clears the other two in the same statement.
   Design: `docs/specs/2026-11-12-small-files-in-postgres.md`.
2. **Hash while uploading.** Every chunk updates an incremental SHA-256 and fills an
   8 MiB part buffer, which is sent to S3 and freed once S3 accepts it. At most two parts
   are in flight.
3. **Bounded memory.** About 16 MiB per upload. A server-wide semaphore caps concurrent
   large uploads (default 32); further uploads wait. `max_file_bytes` is checked as bytes
   arrive.
4. **Complete.** Complete the multipart upload, finalize the hash, and check
   `Content-Digest` if it was sent (on mismatch: abort with `invalid_request`).
5. **Deduplicate inside the write transaction**, as defined in "Blob lifecycle". The
   object just uploaded is deleted only after that transaction commits, and only if an
   existing blob was used.
6. **Failure or disconnect.** Abort the multipart upload. As a safety net, a bucket
   lifecycle rule aborts incomplete uploads after one day, and the orphan-object sweep
   removes completed objects that never got a `blobs` row.

### Blob lifecycle

A database foreign key protects `blobs` rows, not the objects they point to. Reusing a
blob and collecting it are therefore serialized through the `blobs` row lock:

- **Writer** (inside the write transaction, before inserting or updating the node):

  ```sql
  INSERT INTO blobs (tenant_id, sha256, object_key, size_bytes)
  VALUES (:tenant, :sha, :new_object_key, :size)
  ON CONFLICT (tenant_id, sha256) DO UPDATE SET last_used_at = now()
  RETURNING object_key;
  ```

  The upsert locks the row until commit. The node references the returned `object_key`'s
  blob. After commit, if the returned key differs from the key just uploaded, the new
  object is deleted. On a rollback the write was refused for (any 4xx), the new object is
  deleted at once; after a system failure (5xx), whose commit may have succeeded, it is left
  for the orphan-object sweep.
- **Unreferenced-blob sweep** (background):
  1. In one transaction, delete the `blobs` rows with no referencing node or snapshot
     and `last_used_at` older than one hour, locking with `FOR UPDATE SKIP LOCKED` and
     returning their object keys. Commit.
  2. Only then delete those objects from storage.

  A row a writer has locked is skipped. If the sweep commits first, the writer's upsert
  inserts a fresh row that points at the writer's own object, which still exists because
  the writer has not deleted it.
- **Orphan-object sweep** (background): list objects under the tenant prefixes older
  than 24 hours that have no `blobs` row, and delete them. These come from uploads whose
  transaction never committed. This is the only place the 24-hour grace period applies.

Downloads stream from S3 chunk by chunk, with `Range` support, and are never buffered in
full.

### Writes (`PUT`, `batch`)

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
   - upserts the blob row if the content is a blob (see "Blob lifecycle");
   - inserts the node with the inherited `acl_node_id`, or updates it **keeping its
     existing `acl_node_id`** (a file that is its own carrier stays one); `version + 1`;
   - writes the audit row (`create` or `write`) with the node's carrier;
   - writes a snapshot if the policy says so;
   - commits.
3. **Locks.** Shared locks on every ancestor of the physical path, an exclusive lock on
   the physical path itself, taken in sorted order. They serialize "create file `/a`"
   against "create `/a/b`" (invariant 2), and a write against a move, delete, or ACL
   change of any folder above it. Locking the virtual path is not needed: the data and
   the access check both live at the physical path, and a link removed after resolution
   does not change where the write lands.
4. **Parents are implicit.** No rows are created for parent folders.
5. **`batch`** does the same for all its puts and deletes in one transaction: one grouped
   resolver query, locks for every item's physical path in one sorted pass, then bulk
   statements (one delete, one `UPDATE` for existing files, one `INSERT` for new ones, one
   audit insert).
   - **Each item answers for itself.** A malformed request is refused whole before any
     database work; otherwise an item that fails a check gets its own error and the others
     are written. If a bulk statement fails, the remaining items run one by one, each under
     its own savepoint.
   - **`key`** per item works as the `Idempotency-Key` header: a recorded key answers with
     its recorded result.
   - **`external_key`** upserts at the same path only. If the key already belongs to a
     node at a different path, the item fails with `external_key_conflict`; the client
     moves the node with `/v1/move` first. Moving by key inside a batch is future work.
6. **`media_type`** comes from `Content-Type`, or is guessed from the extension.

### Edit

1. Lock the row and check `if_version`.
2. The file must be text: content in `content_text`, or a text blob of at most 5 MB, which
   is fetched, edited and stored again. Binary content, in Postgres or S3, gives
   `invalid_request` ("file is not UTF-8 text").
3. `old` must occur exactly once unless `replace_all` is set. Zero occurrences, or
   several without `replace_all`, gives `invalid_request`.
   - The result's size is computed before replacing anything; above the edit limit (5 MB, the
     same as for blob-stored text) the error is `too_large`, so a `replace_all` cannot exhaust memory.
   - `new` must not contain NUL.
4. Bump the version, write the `edit` audit row and a snapshot if the policy says so,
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
  new carrier (`acl_node_id`) and the old one (`old_acl_node_id`). No snapshots.

### Delete

- **File:** delete the row and write a `delete` audit row with the last content hash.
- **Folder:** all or nothing, like a move. It needs write access on every carrier in the
  subtree, including anchors (see invariant 4). It takes an exclusive advisory lock on the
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

Audit rows and snapshots outlive the nodes they describe, so they are authorized by the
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
- **Snapshots** are bound to a node, not a path:
  - `GET /v1/files/{path}?at_change={id}` succeeds only if `id` is a snapshot of the node
    currently at `path`. Otherwise the answer is `not_found`, even if the path once held a
    different file.
  - The versions of a deleted file are reached by `node_id` (`/v1/versions?node_id=`) and
    authorized by each snapshot's recorded carrier.
- **Restore** needs read access to the snapshot (by its recorded carrier) and write access
  at the destination path. Restoring a deleted file creates a new node there.
  - Restore refreshes the blob's `last_used_at` in the transaction that reads the
    snapshot, so the unreferenced-blob sweep's one-hour grace protects the object until
    the destination write commits, even if the snapshot is pruned in between.
- **`paths` applies to history too.** A snapshot, version, or restore source whose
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

### Reads

- Resolve the path, check access, then serve.
- Read endpoints run in a `REPEATABLE READ READ ONLY` transaction, so the metadata, ETag
  and content of a response all come from one snapshot. Readers never take locks.
- Content in Postgres, text or binary, is returned directly by the read rule, with `Range`
  support and no presigned redirect. A blob is streamed from S3, with `Range` support.
- Every response carries an `ETag`; `If-None-Match` returns `304`. A snapshot read's ETag
  is `"{node_id}:c{change_id}"` and honours `If-None-Match` the same way.
- Snapshot reads (`?at_change=`) follow "History access".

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
| 503 | `unavailable` | Postgres or S3 unreachable, no upload slot within `limits.upload_slot_wait_secs`, no buffered-body slot within `limits.buffered_body_wait_secs`; includes `Retry-After`; the buffered-body cap's 503 also carries `x-mindmount-not-started: true` |

- Logs carry the `request_id` and never include tokens, content, or metadata values.
- A batch refused whole because of one item (the same path twice, a path above another
  item's, a put without its part) adds that `item_index` to the error body. Any other
  failure of an item, such as `link_loop`, `not_a_directory` or two items whose physical
  paths would make one file the ancestor of another, is that item's own result.
- Search returns partial results flagged `complete: false`, with `truncated_reason` set to
  `time`, `bytes`, `scopes` or `limit`, instead of failing.
- A failure partway through never leaves a partial file:
  - an S3 error aborts the upload before any database change;
  - a database error after the upload leaves an object with no `blobs` row, which the
    orphan-object sweep removes.

## Limits

All limits except the batch caps are configurable, and all apply per instance. Defaults:

| Limit | Default |
|---|---|
| Max file size | 5 GiB |
| Inline content, text or binary (tenant setting `inline_max_bytes`) | 256 KB |
| `edit` on a blob-stored text file | 5 MB |
| `batch` (fixed constants, not settings) | 1,000 items, 64 MiB of put bodies plus 8 MiB for the item list and part headers |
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

`serve` runs two jobs, `maintenance` (snapshot retention, unreferenced-blob sweep, idempotency-key
prune; `jobs.maintenance_interval_secs`, default 300) and `orphan_sweep`
(`jobs.orphan_sweep_interval_secs`, default 6 h). Every instance checks every 30 s whether a job is
due. The time of each job's last finish is a row in `job_runs`, so the schedule is shared by all
instances and survives restarts. A job runs on one instance at a time, the one holding its Job lock
(a transaction-scoped Postgres advisory lock, held for the run). If the lock transaction ends early,
the run goes on and another instance may start the same job; every job is safe to run twice at once.
The work of each job:

- **Unreferenced-blob sweep** and **orphan-object sweep**, as defined in "Blob lifecycle".
  The orphan-object sweep lists the whole tenant prefix, so it runs on its own interval,
  at most every `jobs.orphan_sweep_interval_secs` (default 6 h), and checks the listing in
  chunks as it arrives instead of holding it in memory.
- **Snapshot retention:** prune per tenant settings, always keeping the last M per file.
  Blobs freed by pruning are collected by the next unreferenced-blob sweep.

## Object storage

```rust
#[async_trait]
pub trait BlobStore: Send + Sync {
    async fn put(&self, key: &BlobKey, body: ByteStream) -> Result<PutResult>;
    async fn get(&self, key: &BlobKey, range: Option<ByteRange>) -> Result<ByteStream>;
    async fn head(&self, key: &BlobKey) -> Result<Option<BlobMeta>>;
    async fn delete(&self, key: &BlobKey) -> Result<()>;
    async fn presign_get(&self, key: &BlobKey, ttl: Duration) -> Result<Url>;
    /// Keys under `prefix` last modified before `older_than`, as a stream.
    fn list_older_than(&self, prefix: &str, older_than: SystemTime) -> BlobKeyStream;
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
tests can assert that presigned URLs are produced, not that they expire.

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
  - **Blob lifecycle:** a write or restore reusing a blob while the unreferenced-blob sweep
    runs never leaves a committed node without its object; the orphan-object sweep removes
    only objects without a `blobs` row.
  - **Batch writes:** all or nothing with `item_index`; `external_key_conflict`; two items
    nesting through a link are rejected.
  - **Resource bounds:** `replace_all` growth, prefix read-batch over many empty files,
    grep over a file with many matching lines, and a search hitting its time budget all
    stay within their limits.
  - **Audit and snapshots:** an audit row for every change everywhere; snapshots only
    where configured; moves visible through `old_path`; restore.
  - **History access:** revoked access hides history; move rows redact the unreadable
    side; `at_change` rejects snapshots of a previous file at the same path; deleted
    files' versions by `node_id`; `acl` rows admin only; a `paths`-restricted token
    (also `fs:admin`) cannot read, list or restore snapshots from outside its paths.
- **Query-plan tests:** `EXPLAIN` as the row-level-security role. Fail if stat, read,
  list, resolve or the change-log queries plan a full scan of `nodes` or `changes`.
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
- Change subscriptions or webhooks, using `changes.id` as the cursor.
- Grep inside blob-stored text, with a size cap.
- Presigned and resumable (tus) uploads.
- GCS and Azure `BlobStore` implementations.
- Undo built on the audit log and snapshots.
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
  time after losing access, and "as of a date" queries.
