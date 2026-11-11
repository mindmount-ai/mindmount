# agent-fs

A multi-tenant file service for AI agents. Files, folders, and links live in Postgres and
S3-compatible storage behind one HTTP API that enforces per-path permissions, keeps an audit
log of every change, and keeps old versions of files where you ask it to.

## Quickstart

```bash
docker compose up -d                       # postgres, s3mock, migrations, agent-fs (open mode)
curl -T Cargo.toml localhost:7070/v1/files/docs/cargo.toml
curl localhost:7070/v1/files/docs/cargo.toml
curl 'localhost:7070/v1/list?path=/docs'
```

Open mode (`AGENT_FS_AUTH_MODE=none`) is for local use only: requests without identity
headers run as root in the `default` tenant. The compose stack connects as the table owner,
so the server logs that row-level security is bypassed; production does not (see
[Production setup](#production-setup)).

## Authentication

`auth.mode` (or `AGENT_FS_AUTH_MODE`) selects one of two modes:

- **`jwt`** (the default). agent-fs stores no users. It trusts JWTs from the issuers you
  configure:

  ```toml
  [[auth.issuers]]
  issuer = "https://app.example.com"
  audience = "agent-fs"
  jwks_url = "https://app.example.com/.well-known/jwks.json"   # or public_key_file = "issuer.pub"
  ```

  Tokens carry `tenant`, `sub`, optional `groups`, `scope` (`fs:read fs:write fs:admin`),
  and optional `paths` (prefixes the token is limited to). Allowed algorithms: EdDSA, ES256,
  RS256. ES256 keys must be on P-256: another curve fails at startup (a key file) or is skipped (a JWKS). The `Authorization` scheme is matched case-insensitively (`Bearer`, `bearer`), and a 401
  carries `WWW-Authenticate: Bearer`. A token naming an unknown key id triggers a JWKS refetch, at most once every 30 s
  per issuer.

  HS256 (a shared secret) is off by default. To accept it from one issuer, set
  `auth.allow_hs256 = true` and name the environment variable holding the secret, which
  must be at least 32 bytes; the secret itself never goes in the config file:

  ```toml
  [auth]
  allow_hs256 = true

  [[auth.issuers]]
  issuer = "https://app.example.com"
  audience = "agent-fs"
  hs256_secret_env = "AGENT_FS_ISSUER_SECRET"
  ```

- **`none`** (open mode, development only). The caller is taken from headers:
  `x-agent-fs-tenant` (default `default`), `x-agent-fs-principal`, `x-agent-fs-groups`
  (comma-separated) and `x-agent-fs-scope`. Without a principal the request runs as root.

### Development tokens

`agent-fs.example.toml` trusts the development issuer `agent-fs-dev` with the key in
`./dev-keys`, which is what `agent-fs token mint` signs for by default (issuer
`agent-fs-dev`, audience `agent-fs`; override with `--issuer` and `--audience`). From
the repo root:

```bash
docker compose up -d postgres s3
agent-fs migrate --database-url postgres://postgres:postgres@localhost:5433/agent_fs
docker compose exec postgres psql -U postgres -d agent_fs \
  -c "CREATE ROLE agent_fs_server LOGIN PASSWORD 'change-me' IN ROLE agent_fs_app"
agent-fs keys generate --out ./dev-keys   # refuses to replace an existing pair without --force;
                                          # issuer.key is readable by its owner only
AWS_ACCESS_KEY_ID=dev AWS_SECRET_ACCESS_KEY=dev agent-fs serve --config agent-fs.example.toml &

export AGENT_FS_TOKEN=$(agent-fs token mint --key ./dev-keys/issuer.key \
  --tenant demo --sub alice --scope "fs:read fs:write fs:admin")
curl -H "Authorization: Bearer $AGENT_FS_TOKEN" -T Cargo.toml localhost:7070/v1/files/docs/cargo.toml
agent-fs ls /docs                      # the CLI reads AGENT_FS_TOKEN
```

A new tenant's root grants `tenant:*` read and write, so every token of the tenant with
`fs:read` and `fs:write` can use it. To restrict a folder, set its ACL (`agent-fs acl set`,
or `PUT /v1/acl`). Run `cargo run -p agent-fs-cli --` where `agent-fs` is not installed.

## CLI

The `agent-fs` binary talks to the server at `--server` / `AGENT_FS_SERVER` (default
`http://localhost:7070`) and authenticates with `--token-file` / `AGENT_FS_TOKEN_FILE` (a JWT
file) or `--token` / `AGENT_FS_TOKEN`; the two conflict, and `--token` shows in process
listings. Against a
server in open mode (no token), `--tenant` / `AGENT_FS_TENANT` names the tenant. It covers
the whole `/v1` API; paths are absolute agent-fs paths. `serve`, `migrate`, `keys`,
`token` and `mount` are separate and ignore the global `--json`.

**Files and folders**

| Command | Route | Meaning |
|---|---|---|
| `ls <path>` | `GET /v1/list` | List a folder (all pages). |
| `stat <path>` | `GET /v1/stat` | An entry's metadata, including its `metadata` JSON. |
| `tree <path> [-L <depth>] [--per-dir <n>] [-n <limit>]` | `GET /v1/tree` | Walk a folder breadth-first. |
| `cat <path>...` | `GET /v1/files/{path}` | Print files to stdout, in order. |
| `cat --at <change_id> <path>` | `GET /v1/files/{path}?at_change=` | A file as one kept version had it. |
| `put <local\|-> <path>` | `PUT /v1/files/{path}` | Upload a local file or stdin. `put` of a local file sends its length, so the upload has a deadline (10 s plus 1 s per MiB); a file that grows while it is sent is uploaded up to its length at open, as with `curl -T`. `put -` (stdin), and a file that reports no length (a FIFO, a `/proc` file), must be answered within 60 s of the end of its input. |
| `edit <path> --old <text> --new <text> [--all] [--if-version <v>]` | `POST /v1/edit` | Replace text once, or everywhere with `--all`. |
| `mv [--overwrite] <from> <to>` | `POST /v1/move` | Move or rename. |
| `rm <path>` | `DELETE /v1/files/{path}` | Delete one file. |
| `rm -r <path>` | `POST /v1/delete-folder` | Delete a folder and everything under it. |
| `meta set <path> <json> [--if-version <v>]` | `PATCH /v1/metadata` | Set metadata; read it with `stat`. |
| `lookup (--id <uuid> \| --key <external key>)...` | `POST /v1/lookup` | Find entries by node id or external key. |

**Search and history**

| Command | Route | Meaning |
|---|---|---|
| `grep [-i] [-F] [-l] [-c] [--include <glob>] <pattern> <path>` | `POST /v1/grep` | Search file contents. |
| `glob <pattern> <path>` | `POST /v1/glob` | Find paths by glob. |
| `log [-r] [-n <limit>] <path>` | `GET /v1/changes` | The change log. |
| `versions <path> [-n N]` | `GET /v1/versions` | A file's current version and its kept ones, newest first, at most N (50). |
| `restore <change_id> [--to <path>] [--if-version <v>]` | `POST /v1/restore` | Copy a version into a new current version. |

**Administration** (needs `fs:admin`, except `acl readable`, which needs `fs:read`)

| Command | Route | Meaning |
|---|---|---|
| `ln [--traverse] <target> <link>` | `POST /v1/links` | Create a link (target first, as Unix `ln`). |
| `ln -d <link>` | `DELETE /v1/links` | Delete a link. |
| `acl get <path>` | `GET /v1/acl` | The ACL carrier, whether it is explicit, and its entries. |
| `acl set <path> [<entry>...]` | `PUT /v1/acl` | Replace the path's entries; none means admin only. |
| `acl clear <path>` | `DELETE /v1/acl` | The path inherits its parent's ACL again. |
| `acl readable` | `GET /v1/acl/readable-ids` | The ACL carriers the caller can read. |
| `anchor set <path> [--snapshots on\|off\|inherit]` | `PUT /v1/anchors` | Make a folder an anchor (default `inherit`). |
| `anchor rm <path>` | `DELETE /v1/anchors` | Remove an anchor. |
| `settings get` | `GET /v1/tenant/settings` | Tenant settings. |
| `settings set <key>=<value>...` | `GET`, then `PUT /v1/tenant/settings` with `If-Match` | Change only the named keys; `key=default` clears one. |

`settings set` reads the current settings with their `ETag` and writes them back with only the
named keys changed, because the route replaces every setting. The write carries `If-Match`: when
another admin changed the settings in between, it reads them again and re-applies the named keys
(up to 3 times), so neither change is lost. Tenant settings need an `fs:admin` token without
`paths`, or with `/` among them.

An ACL entry is `<principal>=<access>`: the principal is `user:<id>`, `group:<id>` or
`tenant:*`, the access is `r` or `rw`. For example `user:bob=rw`, `group:eng=r`,
`tenant:*=rw`. Anything else is a usage error before any request.

Text output prints a control character in a name as its escape (`\n`, `\u{1b}`), so one
record stays one line; `--json` has the exact names.

`--json` prints the server's response shape (see `/v1/openapi.json`) as one JSON
document and a newline. `cat --json` prints `{path, etag, media_type, size_bytes,
content | content_base64}` per file (`content_base64` when the bytes are not UTF-8);
several paths print an array. Commands whose route returns nothing print
`{"deleted": path}`, `{"unlinked": path}`, `{"acl_cleared": path}` or
`{"anchor_removed": path}`. So `rm --json` prints `{"deleted": "<path>"}`, while
`rm -r --json` prints the server's `{"deleted": <count>}`. The server streams `grep` as
NDJSON; `grep --json` collects those records into one array (a CLI construct), each
`{"type": "match" | "file" | "summary", ...}`, the summary last.

Exit status: 0 on success, 1 on a request or I/O error, 2 on a usage error (clap's text,
also with `--json`). Errors go to stderr: `<code>: <message>` for a server error (for
example `not_found: /docs/a.txt`), `error: <message>` for a client error. With `--json`,
a request error is the server's error body, or `{"code": "client_error", "message": ...}`.
`cat` of several paths prints the ones it can read and exits 1 if any failed. A closed stdout
(`agent-fs ls / | head -1`) is not an error: the command stops and exits 0, unless an earlier
path of the same `cat` already failed (then it exits 1). `cat` gives up on a file whose body
sends nothing for 10 s (the client's stall timeout) and reports a timeout.

## Concepts

- **Folders are implicit**: they exist while something is under them.
- **Anchors** are explicit folder rows that carry an ACL, a version policy, or are link targets.
- **ACL**: the nearest carrier (anchor or file) decides; entries name a `user`, `group`, or the
  whole `tenant`. A carrier with no entries is admin-only.
- **Links** (admin-only) point at a file or folder. Access is checked on the target. Search
  follows a link only when it was created with `traverse: true`.
- **History**: every change is in the audit log (`/v1/changes`); every file has a current
  version, and under anchors with `snapshots: true` (the policy keeps its name) the previous
  versions are kept too: up to `snapshot_keep_last` of them (20) for `snapshot_retention_days`
  (90), then pruned. The retention age counts from when a version was written, not from when
  it stopped being current. With the policy off, an overwrite keeps no previous version. Each
  kept version is a full copy of the content, so under a folder that tools rewrite in place the
  policy can hold up to `snapshot_keep_last` full copies of a file for the whole retention
  period. `GET /v1/versions` lists the current version and the kept ones; `restore` and
  `cat --at` address a version by its change id, and a restore copies it server-side into a
  new object (refused above 5 GiB for now). Deleting a file, a folder, or overwriting by move
  deletes all of its versions: a deleted file can no longer be listed or restored. A
  `/v1/changes` query runs under the search time budget (`limits.search_time_budget_ms`,
  10 s): a recursive query over a huge tree that runs out answers 503 with `Retry-After`;
  narrow it with `since`, `until`, `actor`, `op` or a smaller `path`.

## API

The OpenAPI document is served at `/v1/openapi.json` and describes every `/v1` operation:

- files: `GET`/`PUT`/`DELETE /v1/files/{path}`, `/v1/stat`, `/v1/list`, `/v1/lookup`,
  `/v1/edit`, `/v1/write-batch`, `/v1/read-batch`;
- structure: `/v1/move`, `/v1/delete-folder`, `/v1/metadata`, `/v1/links`, `/v1/anchors`;
- permissions and settings: `/v1/acl`, `/v1/acl/readable-ids`, `/v1/tenant/settings`;
- search: `/v1/glob`, `/v1/grep`, `/v1/tree`;
- history: `/v1/changes`, `/v1/versions`, `/v1/restore`.

Conditional and retried requests:

- `If-Match` on `GET`/`HEAD` (also with `Range`) serves only that version; `412` otherwise.
- `GET` and `PUT /v1/tenant/settings` carry an `ETag`; `PUT` with `If-Match` stores the
  settings only while they still have that tag (`412` otherwise); without it, it replaces them.
- `If-None-Match` on `GET`/`HEAD`: one tag, a list, weak tags (`W/"…"`) or `*`; `304` when
  any names the current version. On `PUT`, `DELETE` and appends only `If-None-Match: *`
  (create only) is accepted, and never together with `If-Match`: `400` otherwise.
- `PUT`, `DELETE`, `POST /v1/move` and appends accept `Idempotency-Key: <uuid>`. A retry
  with the same key after a lost response gets the first attempt's result (kept 24 h,
  `jobs.idempotency_retention_secs`; after that the key is free for a new operation).
- `POST /v1/edit` and `POST /v1/write-batch` take no key. A `503` with
  `x-agent-fs-not-started: true` (the buffered-body cap) means the request did nothing, so the
  client sends it again after its `Retry-After` (at most 5 s); any other failure of these two
  is final. Other retries keep their backoff and do not read `Retry-After`.
- `POST /v1/files/{path}?append` with `If-Match` adds the body to the end of that version.
- `POST /v1/move` with `overwrite: true` and `target_if_match` replaces the destination only
  while it is still that version.
- `POST /v1/read-batch` prefix mode pages with `cursor` (the previous response's
  `next_cursor`), caps inline content with `inline_max_bytes` (`0`: metadata only), and with
  `include_links_and_anchors` also returns links and readable anchors. A prefix read stops at
  the search time budget (`limits.search_time_budget_ms`) with `complete: false`, or answers
  `503` if it found nothing to return yet.
- `GET /v1/versions` pages with `limit` (100, at most 1000) and `cursor`; keep following
  `next_cursor` while it is set, since a page can be empty.
- An entry whose path through a link would be over 4096 bytes is left out of `list` and
  read-batch, as in `tree`, `glob` and `grep`. So a `list` or read-batch page can be empty
  while `next_cursor` is set: keep following it until it is null.

Errors: every error an operation returns is a JSON `ApiError` (`code`, `message`,
`request_id`, ...), including a malformed body or query string (`400 invalid_request`) and
a body over a route's limit (`413 too_large`).
A request body with a field the API does not know is refused with 400 naming it, so that a
misspelled option (such as `if_version`) never runs unconditionally.

Outside `/v1`: `/health` on the API port, and `/metrics` on its own listener (`metrics_listen_addr`).

## Configuration

`agent-fs serve --config agent-fs.toml` (or `AGENT_FS_CONFIG`). Every key can be overridden
with `AGENT_FS_*` env vars, `__` separating nested keys:

| Variable | Key | Notes |
|---|---|---|
| `AGENT_FS_DATABASE_URL` | `database_url` | The server's (non-owner) login role. |
| `AGENT_FS_AUTH_MODE` | `auth.mode` | `jwt` (default) or `none`. |
| `AGENT_FS_LISTEN_ADDR` | `listen_addr` | Default `0.0.0.0:7070`. |
| `AGENT_FS_METRICS_LISTEN_ADDR` | `metrics_listen_addr` | Prometheus `/metrics`. Default `0.0.0.0:9464`; keep it off the public network. |
| `AGENT_FS_BLOBS__BUCKET` | `blobs.bucket` | Also `BACKEND`, `REGION`, `ENDPOINT`, `FORCE_PATH_STYLE`, `PREFIX`. |
| `AGENT_FS_LIMITS__*` | `limits.*` | Size, batch and search limits, for example `max_subtree_nodes` (100000), the most nodes a folder delete or move may touch before it answers `413`. |
| `AGENT_FS_JOBS__*` | `jobs.*` | `ENABLED`, `INTERVAL_SECS` (300), `OBJECT_DELETE_GRACE_SECS` (3600), `UPLOAD_STALE_AFTER_SECS` (900), `IDEMPOTENCY_RETENTION_SECS` (86400). |
| `AGENT_FS_MIGRATE_DATABASE_URL` | — | Owner role for `agent-fs migrate`. |
| `AGENT_FS_LOG_FORMAT` | — | `json` for JSON logs. |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | — | Exports traces over OTLP when set. |

See `agent-fs.example.toml` for a full file.

The server image runs as the non-root uid/gid 10001, so bind-mounted config and key files must be
readable by it.

## Production setup

1. **Database roles.** Run migrations as an owner role:
   `agent-fs migrate --database-url postgres://owner@…`. The migration creates the
   `agent_fs_app` group role. The server connects as a separate login role that is a member
   of it and does *not* own the tables. Row-level security is enabled but not forced, so a
   table owner (or a `BYPASSRLS` role, or a superuser) bypasses it, and tenant isolation then
   rests on the application alone. The server logs a warning at startup when its role
   bypasses row-level security.

   ```sql
   CREATE ROLE agent_fs_server LOGIN PASSWORD '…' IN ROLE agent_fs_app;
   ```

2. **Lock table.** Writes take one transaction-scoped advisory lock per path: the written
   path exclusively and every ancestor folder shared, all in one statement in a global path
   order. A single-file write, move, link or ACL change needs only a few dozen. A
   `write-batch` needs one per distinct path across its items, roughly
   `items × (ancestor folders not shared with other items + 1)`, plus a few hundred relation
   locks. Measured on 1,000-item batches (`tests/bench.rs`):

   | Batch | Advisory locks | Peak `pg_locks` entries |
   |---|---|---|
   | 1,000 files in 50 shared folders | 1,053 | 1,376 |
   | 1,000 files, each in its own 4-folder chain | 5,003 | 5,109 |

   Postgres sizes its shared lock table as roughly `max_locks_per_transaction ×
   (max_connections + max_prepared_transactions)`, about 7,700 entries with the defaults
   (64 × ~120 backends). Two deep batches at once exhaust it ("out of shared memory").
   Size it for your peak of concurrent batches: for example, four concurrent worst-case
   batches need about 20,000 entries, so `max_locks_per_transaction = 256` with 100
   connections. Shallow batches that share folders need far fewer.
   The other recommended settings are in item 3.

3. **Postgres settings.** The defaults suit a laptop. For a small production host (2 vCPU and
   4 GB RAM for the whole stack, Postgres getting about 2 GB of it) use the values below; scale
   `shared_buffers` and `effective_cache_size` with the RAM Postgres gets. They are the file
   `bench/mount/postgres.production.conf`, which the benchmarks use too.

   | Setting | Default | Recommended | Why |
   |---|---|---|---|
   | `shared_buffers` | 128 MB | `1GB` | About a quarter of the RAM Postgres gets. Single `DELETE` times grew faster than linearly once a tenant passed 128 MB. |
   | `effective_cache_size` | 4 GB | `2GB` | A planner hint, not an allocation: what Postgres plus the OS can cache, so the planner prefers index plans. |
   | `max_connections` | 100 | `100` | Unchanged. The server's pool (`limits.database.db_max_connections`, 32) leaves room for `migrate`, `psql` and the job runner. |
   | `max_locks_per_transaction` | 64 | `256` | See item 2. Needs a restart. |
   | `work_mem` | 4 MB | `16MB` | Per sort or hash node, per query: folder moves, deletes, list and grep queries sort pages. Lower this first if memory is tight. |
   | `maintenance_work_mem` | 64 MB | `256MB` | Index builds and `VACUUM`, such as migration 0005's index build on a large tenant. |
   | `wal_compression` | off | `on` | An 800k-file move wrote 2.4 GB of WAL; compressing full-page images cuts that at small CPU cost. Shown as `pglz` by `SHOW`. |
   | `max_wal_size` | 1 GB | `4GB` | A big move writes WAL faster than the default allows and forces checkpoints mid-operation. |
   | `checkpoint_timeout` | 5 min | `15min` | Fewer checkpoints, with the larger `max_wal_size`. |
   | `random_page_cost` | 4.0 | `1.1` | SSD or EBS; the default assumes spinning disks and can steer the planner away from the path indexes. |
   | `synchronous_commit` | on | `on` | Never turn it off: the audit log must be durable when the request returns. |

4. **Object storage.** S3-compatible bucket; credentials come from the standard AWS chain
   (env vars, IAM role / IRSA). Install the abort-incomplete-uploads lifecycle rule once:
   `agent-fs migrate --database-url … --s3-lifecycle --config agent-fs.toml`.

5. **Background jobs** (version retention, stale uploads, the delete queue) run inside
   `serve`; one instance at a time holds the Postgres advisory lock that elects the runner.
   The server never lists the bucket and runs no sweeps: each version owns its object, and
   a statement that releases one queues its key in `object_deletes`. A worker deletes a
   queued object once `jobs.object_delete_grace_secs` (3600; at least
   `limits.presign_ttl_secs`) has passed since the release, so a download or presigned URL
   in flight keeps its object. It sends one `DeleteObjects` per 1,000 keys and holds those
   rows locked in one transaction while the call runs, so an operator-set
   `idle_in_transaction_session_timeout` must exceed a `DeleteObjects` call. A failed key
   backs off from 1 s, doubling to 1 h, and its row is never dropped. An upload in flight
   holds a row in `object_uploads`, refreshed every 60 s; after
   `jobs.upload_stale_after_secs` (900) without a refresh its object is queued. Retention
   reads only the kept (non-current) versions, never a current one.

6. **Slow clients.** A request body that sends nothing for `limits.body_idle_timeout_secs`
   (60) fails with 400; a long upload that keeps sending is never cut. A large upload waits
   at most `limits.upload_slot_wait_secs` (30) for one of `limits.large_upload_concurrency`
   slots, then gets 503 with `Retry-After`. `write-batch` and `edit` read their whole body
   before they run; at most `limits.buffered_body_concurrency` (8) of them run at once per
   server, and the next waits up to `limits.buffered_body_wait_secs` (10) for its turn, then
   gets 503 with `Retry-After` and `x-agent-fs-not-started: true`. The client sends such a
   request again after at least its `Retry-After` (up to 5 s), and waits up to 60 s for an
   `edit` or `write-batch` answer.

7. **Observability.** Prometheus metrics at `/metrics` on `metrics_listen_addr` (default
   `0.0.0.0:9464`), not on the API port. The endpoint is unauthenticated: expose that port only
   to your scraper. Set `OTEL_EXPORTER_OTLP_ENDPOINT` to export traces. Watch the delete
   queue: `agent_fs_object_deletes_pending` (rows queued),
   `agent_fs_object_deletes_oldest_due_seconds` (how long the most overdue row has waited;
   0 when none is due) and `agent_fs_object_deletes_failing` (rows past 10 attempts, each
   also logged once as a warning). The instance that ran the last jobs pass publishes them,
   and an instance that loses the leader lock keeps its last values, so aggregate with
   `max`, not `sum`.

## Performance

`cargo test --release -p agent-fs-server --test bench -- --ignored --nocapture` seeds one
tenant with 110,000 files (22,000 folders) and 20 neighbour tenants in the same partition,
then times requests over loopback HTTP. The targets are steady-state: before sampling, the
benchmark opens every pooled database connection and sends each kind of request across all
of them, and every request is built before its timer starts. Results on an Apple-silicon Mac
with Postgres in Docker Desktop (database round trip ≈ 0.28 ms), release build, two runs
(the slower one shown). These numbers used the default Postgres profile; the scale
measurements are in `docs/benchmarks/2026-11-09-baseline-report.md`.
`BENCH_PG_PROFILE=production` runs the benchmark with the settings from "Production setup",
item 3 (the default profile keeps `fsync` off, the production profile has it on).

| Operation | Target | p50 | p99 | Met |
|---|---|---|---|---|
| stat | p99 < 10 ms | 1.0 ms | 1.5 ms | yes |
| inline read | p99 < 10 ms | 1.0 ms | 3.2 ms | yes |
| list, first page of 22k children | p50 < 5 ms | 3.1 ms | 6.0 ms | yes |
| literal grep over 110k files | p50 < 500 ms | 170 ms | 190 ms | yes |
| `write-batch`, 1,000 files | p50 < 300 ms | 139 ms | 149 ms | yes |
| `write-batch`, 1,000 files, deep paths | — | 146 ms | 152 ms | — |

The first request on a fresh connection pool is slower and is not held to the targets:
stat about 6 ms, inline read 4–5 ms, list about 39 ms. A batch takes all its advisory locks in
one statement, so its time no longer grows with one database round trip per lock (before:
1,000-file batch p50 359 ms, deep 927 ms, with a 0.33 ms round trip). The list query is
planned for its actual parameters on every call: a cached generic plan made the list p50
flip between runs from about 3 ms to about 12.5 ms.

## Mount

`agent-fs mount` shows a tenant's files (or one subtree of them) as a folder, so programs
that only know how to read and write files can work on agent-fs. It is Linux only (FUSE)
and is built with `--features mount` (the `Dockerfile`'s `mount` target does this). It
needs `/dev/fuse` and `fusermount3` (the `fuse3` package: `fuser` always mounts through
`fusermount3`, even as root). Never run it on a macOS or Windows host; use a Linux
container.

```
agent-fs mount <mountpoint> [--server URL] [--root /path] [--read-only]
               [--token-file F | --token JWT] [--tenant T]
               [--uid N --gid N] [--cache-dir D] [--config F]
```

- `<mountpoint>`: where to mount; created if missing. A stale mount left there by a dead
  process is lazily unmounted on start.
- `--server` (`AGENT_FS_SERVER`, default `http://localhost:7070`): the agent-fs server.
- `--root` (default `/`): the server path shown at the mount point. Several subtrees mean
  several mounts.
- `--read-only`: every write returns `EROFS` locally, with no request.
- A `create` or `mkdir` in a folder the server shows as not writable returns `EACCES` at once, for
  root too, with no request.
- `--token-file` (`AGENT_FS_TOKEN_FILE`): a JWT file, re-read when it changes and after a
  `401` (the request is then retried once). It conflicts with `--token`, as for every command.
- `--token` (`AGENT_FS_TOKEN`): a fixed JWT. With neither, the mount uses open mode (no
  token) in `--tenant` (`AGENT_FS_TENANT`, default `default`), which works only when the
  server runs with `auth.mode = "none"`.
- `--uid` / `--gid`: the owner shown for every entry; give both or neither. Set them to
  the workload's user. They default to the mount process's own user and group. The mount
  is opened to other users (`allow_other`); the kernel checks the shown modes and the
  server checks the token.
- `--cache-dir` (default `/var/cache/agent-fs`): a parent folder for the mount's content
  cache and write buffers. Several mounts may share it: each works only inside its own
  locked `mount-<random>/` folder and removes only the marked folders that crashed mounts
  left behind, never anything else.
- `--config`: a TOML file with tuning settings (see [Mount settings](#mount-settings)).

The mount runs in the foreground.

How it behaves:

- Names and attributes are cached for 1 s, folder listings are fetched on every
  `opendir`, and file content is cached on disk, validated by the file's ETag. Files
  larger than 8 MiB are read with ranged requests (1 MiB chunks) instead of being
  fetched whole; a sequential reader keeps four chunks fetched ahead
  (`read_ahead_chunks`). A file that grows past 8 MiB just before it is opened is still
  read by ranges, never downloaded whole. If another writer saves a new version of a
  large file while it is open, reads fail rather than mix versions: `EIO` for ordinary
  (page-cached) reads, since the kernel reports any failed page read as `EIO`, and `ESTALE` for `O_DIRECT`
  reads. The conflict is listed in `/.agent-fs/errors`; opening the file again reads the
  new version.
- Written data is saved on `close` and `fsync`. A file only created or truncated is saved
  at its last release (see below). Saves are conditional on the version this mount
  last read or saved for the file (else the version current when it was opened for
  writing). If someone else changed the file since, the save fails with `ESTALE` and the
  problem is listed in `/.agent-fs/errors`. There are no conflict copies.
- Within one mount, a reader sees writes that are not saved yet.
- A file replaced by a folder (or the reverse) on another client shows as the new kind;
  descriptors already open on the old file keep reading it and save nothing. A folder made
  or a file created in this mount and not saved yet keeps its kind instead, and so does a
  folder with such a file below it: its save then fails with an error rather than losing
  the data. The unsaved file stays readable by name: copy it elsewhere (`cp`) and close it
  to save its contents. Once the file is closed, the folder shows the server's file.
- The `mtime` and `ctime` of a change that waits for its save are the local change time.
  This mount keeps that time for the version it saved. Other mounts, and this mount after
  a restart, show the server's time, so `mtime` can differ across mounts and moves once
  on remount.
- `cat a > b` and `echo two > f` upload once. A file changed only by `O_TRUNC`, a plain
  create or a `truncate` (`touch`, `: > f`) is saved when its last descriptor is
  released, just after `close()` returns. A failed save there shows only in
  `/.agent-fs/errors`, and other mounts and API clients do not see the file until then
  (not while another descriptor keeps it open). `>>` sends only the new bytes.
- A save whose response was lost is retried with the same idempotency key on the next
  `close` or `fsync` while another descriptor keeps the file open, so it is never applied
  twice. A `rename` or `unlink` of the file settles it first. After the last close
  unsaved written data is discarded and listed in `/.agent-fs/errors`.
- A save or create inside a folder being renamed waits for the rename and lands under the
  new name.
- Empty folders exist only in the mount until a file is written inside them.
- Links appear as symlinks. They cannot be created through the mount. A link whose target
  is outside the mount root (`--root`) reads as `[../…/].agent-fs/outside-root/<target>`,
  which never resolves, so it can never reach a file on the host.
- There are no executable bits: run scripts with their interpreter.
- Some names are rejected when creating a path below the mount root and return `EPERM`:
  `node_modules`, `.venv`, `venv`, `__pycache__`, `.git`, `target`, `.tox`, `.mypy_cache`,
  `.pytest_cache`, `.cache`, `*.swp`, `*.swo`, `*~`, `.#*` and `4913`. Install
  dependencies outside the mount. Replace the list with `rejected_names`.

### The status folder

`/.agent-fs/` at the mount root is virtual and read-only. It is not shown in listings or
`grep -r`, and a server entry with that name at the mount root is hidden.

- `status`: `key: value` lines: server, root, read-only, `reachable`, last success, last
  error, token expiry, dirty buffers, cache usage and request counts. `reachable` is
  `unknown` before the first request, then `yes` or `no`. Reading the file fails if the
  mount process is gone, so it works as a health check (an empty folder does not).
- `errors`: the last 100 problems, one line each (time, operation, path, error, detail),
  such as saves lost to `ESTALE`. The same lines go to the mount's log (standard
  output). A line repeating the previous one's operation, path and error within 1 s is
  dropped.
- `df` and other free-space checks see a synthetic 1 TiB, all free.

### Shutdown

On `SIGTERM` or `SIGINT` the mount first lazily detaches itself (new opens stop; files
that are open still save when they are closed), then uploads every dirty buffer at once
within `shutdown_flush_deadline_secs` and logs any it could not save, then waits up to
5 s for the FUSE session to end. If processes still hold the mount, it saves (or logs as
not saved) the writes they made since, within at most 2 s, and exits regardless. A second
`SIGTERM` or `SIGINT` during this stops the mount at once: it logs how many buffers were not
saved and exits with status 1. The whole shutdown takes at most
`shutdown_flush_deadline_secs` plus 5 s. If someone unmounts it instead, every file was
already closed: written data its own close did not save was discarded and listed in
`/.agent-fs/errors`, so there is nothing left to save and the mount exits.

## Mount settings

The `--config` TOML file may set any of these keys; leave out the ones you do not need.
Unknown keys are an error.

| Key | Default | Meaning |
|---|---|---|
| `attr_ttl_ms` | `1000` | How long the kernel caches attributes and names (must be above 0) |
| `negative_ttl_ms` | `1000` | How long the kernel caches "not found", only after a real `404` |
| `metadata_freshness_ms` | `1000` | How long a file's metadata record is trusted (must be above 0) |
| `cache_capacity_bytes` | `1073741824` | Size limit of the on-disk content cache |
| `whole_file_max_bytes` | `8388608` | Files up to this size are fetched whole; larger ones by ranges |
| `range_chunk_bytes` | `1048576` | Size of a ranged read (above 0, at most 67108864) |
| `read_ahead_chunks` | `4` | Chunks fetched ahead of a sequential reader of a large file (0: none) |
| `max_in_flight` | `64` | Requests to the server at the same time |
| `shutdown_flush_deadline_secs` | `20` | Time allowed to upload dirty buffers at shutdown |
| `rejected_names` | the list above | Name patterns (globs) refused with `EPERM` |

A TTL of 0 is refused: it turned `ls -l` on 20,000 entries into 100,000 requests.

## Running the mount as a sidecar

[`docker/mount/docker-compose.example.yaml`](docker/mount/docker-compose.example.yaml) runs the server, a
mount container and an unprivileged workload that sees the mounted files:

```bash
docker compose -f docker/mount/docker-compose.example.yaml up -d --build
docker compose -f docker/mount/docker-compose.example.yaml exec workload ls -l /workspace/fs
docker compose -f docker/mount/docker-compose.example.yaml down -v
```

- The mount container gets `/dev/fuse`, `SYS_ADMIN` and, on hosts with AppArmor,
  `apparmor:unconfined`. The workload gets nothing.
- A FUSE mount made in one container reaches another container only through a bind mount
  whose source is on a shared mount: `rshared` on the sidecar and `rslave` on the
  workload. On Docker Desktop the source must be inside the Linux VM under
  `/var/lib/docker/...` (other VM paths are not shared); on Linux any path works.
  `AGENT_FS_SHARE_DIR` sets the parent folder and defaults to
  `/var/lib/docker/agent-fs-share`.
- Set `--uid` and `--gid` to the workload's user (the example uses `1000:1000`). The image
  enables `user_allow_other` so the workload can reach the mount.
- Health checks read `/.agent-fs/status`. If the sidecar is gone, the mounted folder is
  empty, so check the status file rather than the folder.
- Give the container a `stop_grace_period` longer than the flush deadline plus 5 s
  (the example uses 30 s with the default 20 s deadline) so a stop saves dirty buffers.
- A sidecar that died without unmounting leaves a dead mount in the share folder, which
  blocks `docker compose down -v`. `docker/mount/cleanup-share.sh <share-dir>` lazily
  unmounts it and removes the folder.

## Kubernetes

```yaml
spec:
  initContainers:
    - name: agent-fs-mount            # native sidecar (Kubernetes 1.29+)
      image: agent-fs-mount:latest
      restartPolicy: Always
      args: ["mount", "/shared/fs", "--uid", "1000", "--gid", "1000",
             "--token-file", "/var/run/agent-fs/token"]
      env: [{ name: AGENT_FS_SERVER, value: "http://agent-fs:7070" }]
      securityContext: { privileged: true }   # required by Bidirectional propagation
      volumeMounts:
        - { name: fs, mountPath: /shared, mountPropagation: Bidirectional }
        - { name: token, mountPath: /var/run/agent-fs, readOnly: true }
      startupProbe:
        exec: { command: ["cat", "/shared/fs/.agent-fs/status"] }
        periodSeconds: 1
        failureThreshold: 30
  containers:
    - name: sandbox
      securityContext: { runAsUser: 1000, runAsGroup: 1000 }
      volumeMounts:
        - { name: fs, mountPath: /workspace, mountPropagation: HostToContainer }
  volumes:
    - { name: fs, emptyDir: {} }
    - { name: token, secret: { secretName: agent-fs-token } }
```

- The sandbox has no token and no privileges.
- Whoever writes the token file is the platform's job. A common pattern: the platform
  projects a Kubernetes ServiceAccount token into the sidecar only, its backend verifies it
  (TokenReview), looks the sandbox up by pod uid, and returns a short-lived JWT that the
  sidecar writes to the token file. The mount re-reads the file when it changes.
- After a sidecar restart the mount lazily unmounts the stale mount and mounts again.
- gVisor and Kata runtimes may not propagate mounts; verify per runtime.
- A node-level driver could hand the sidecar an open `/dev/fuse` descriptor (`fuser`'s
  `Session::from_fd`) so that `privileged` is not needed. That is feasible and not built.

## Mount limitations

- The mount keeps an inode and a small per-file entry for every path it has seen until it
  exits (FUSE `forget` is not honoured), so a long-running mount over a large tree grows
  slowly.
- Renaming a folder with more than `limits.max_subtree_nodes` (100000) nodes fails with `EFBIG`.
- Ctrl-C does not interrupt a hung request: `fuser` 0.18 does not handle `FUSE_INTERRUPT`,
  so the request ends at its timeout. `SIGKILL` works at once.
- Shared writable `mmap` works when the program writes through the mapping and then
  closes the file or calls `msync` (`fsx` with mmap operations passes). A write through
  a mapping after the file's last descriptor was closed, with no `msync`, is not
  uploaded: it is discarded when the mapping goes away and listed in `/.agent-fs/errors`.
- Hard links, symlink creation, special files, owners and modes are not supported.
- A mount does not tell its processes apart for conflicts: one mount, one actor.
- A create inside an empty folder that a rename is replacing is not held back (only the
  rename's source is).
- Server folders are implicit. A folder the mount empties itself (`rm`, `mv` of its last
  entry) stays as an empty folder in that mount only, like one made by `mkdir`: other
  mounts do not see it and a restart forgets it. A folder emptied by another client or
  mount vanishes, so a process working inside it gets `ENOENT`, unless this mount
  removed something from it earlier and has not seen it on the server since (then it is
  kept as well).
- An empty folder this mount keeps or made with `mkdir` shows only this mount's entries
  until a listing of its parent shows it, or a lookup finds an entry below it (that folder
  and every local folder above it); from then on it is listed from the server.
- Right after `ftruncate`, `stat` can still show the attributes from before it; the new
  times show once the 1 s attribute cache expires.

## Mount benchmark

`docker/mount-e2e/run.sh --bench` runs the smoothness benchmark (`tests/bench.py`) on
mount B (direct to the server, no proxy) before the e2e suite and prints the table below.
Requests are the mount's own counters from `/.agent-fs/status`, read through a descriptor
held on `/.agent-fs` so that reading them never walks (and revalidates) the mount root.

Two assert modes:

- **Requests** (default, `BENCH_ASSERT=1`): a missed request count or request kind fails
  the run. These are deterministic, so CI runs this mode. `BENCH_ASSERT=0` only reports.
- **Time** (`BENCH_ASSERT_TIME=1`): a missed time target fails the run too. Times depend
  on the machine; without this flag a time miss is reported as `slow` and does not fail.

Measured 2026-10-25 (after the final-review fixes) on an Apple M4 Pro, Docker Desktop
29.7.2 (14 CPUs, 13.6 GiB for the VM), release builds from `docker/mount/Dockerfile` and
the server `Dockerfile`. Two full runs on fresh stacks: `run.sh --bench` (exit 0, e2e all
green) and `BENCH_ASSERT_TIME=1 run.sh --bench` (exit 1 on the `find` and cold 50 MB
read times). The same machine was slower that day than in earlier runs: the tree before
the fixes, benchmarked the same day, measured `find` 0.57 s, first `grep -r` 1.59 s and
the cold read 0.75 s.

| Operation | Spec target | Run 1 | Run 2 (time asserted) | Met |
|---|---|---|---|---|
| `ls -l`, 20,000 entries | ≤ 1 s, ≤ 20 list, ≤ 3 stat per started second, nothing else | 0.85 s, 23 (list 20, stat 3) | 0.81 s, 23 | yes |
| `find`, 5,120 files in 585 folders | ≤ 0.5 s | 0.56 s, 9 (read_batch 6, list 2, stat 1) | 0.53 s, 9 | requests yes, time no (0.57 s before the fixes) |
| First `grep -r` | ≤ 2 s | 1.58 s, 22 (read_batch 12, list 3, stat 7) | 1.56 s, 26 | yes |
| Repeat `grep -r` | ≤ 1.5 s, metadata-only subtree pages, no content re-transfer | 1.16 s, 20 (read_batch 12, get 0) | 1.14 s, 26 | yes |
| Editor-style save | ≤ 5 requests | 3 (put 1, move 1, stat 1) | 3 | yes |
| 50 MB read, cold | ≥ 150 MB/s (≤ 0.33 s) | 0.43 s (117 MB/s), 50 ranges + 3 stat | 0.40 s (124 MB/s), 50 ranges | requests yes, time no |
| 50 MB read, repeat | no content `GET`/range, ≤ 1 `stat` | 0 requests, 0.008 s | 0 | yes |
| `stat` of a cached entry | 0 requests | 0 | 0 | yes |
| `>>` append to a 15 MB file | 1 request | 1 (append) | 1 | yes |

What the request counts rest on:

- A range chunk is fetched once: concurrent reads of the same chunk (the kernel's 128 KiB
  pieces in flight, a read-ahead) join one request, and each chunk gets at most one
  read-ahead. Before this, a cold 50 MB read sent 166–182 ranges for 50 chunks.
- A repeat recursive walk leaves content out of its subtree pages while the content cache
  has evicted nothing since the walk that brought the content; unchanged files open from
  the cache. In the benchmark, `find` brings the content and both `grep -r` runs reuse it.
- A `grep -r` that runs longer than the 1 s freshness window reads its subtree a second
  time (12 `read_batch` pages instead of 6) and re-stats the entries whose records
  expired; that is the walk's length, not a failed read.
- `ls -l` on 20,000 entries is 20 `list` pages. Its `stat`s revalidate the path walk
  (mount root, benchmark folder, listed folder) each time the 1 s TTL expires, so a slower
  run sends more of them; the benchmark allows 3 per started second (`3 * (floor(s) + 1)`)
  and no other kind of request.

The cold 50 MB read still misses its time target. Each change was measured on its own
(cold read, seconds): before the fixes 0.75; reading only the requested bytes of a
cached chunk 0.60 (measured while other tests ran); four chunks of read-ahead instead of
one 0.36; asking the kernel for 4 MiB of read-ahead and 64 background requests 0.40;
caching downloaded chunks off the read path, with O(log n) eviction, 0.41. Diagnosis:
the range requests are no longer what the reader waits for (the time stopped moving once
four chunks were read ahead), and the server alone serves 50 sequential 1 MiB ranges at
160–330 MB/s from the runner container. What is left is the kernel's read path. FUSE
cannot raise read-ahead above what the kernel offers at `init` (its block-device
read-ahead, 128 KiB by default), so `cat` arrives as about 400 reads of 128 KiB, one or
two at a time, and each read is a round trip through the kernel, the FUSE loop thread and
a tokio task: about 1 ms each in this VM, about 0.4 s in all. (The per-read cost is an
estimate from those numbers, not a profile.) Going faster needs the kernel side: a larger
`read_ahead_kb` for the mount's backing device (a host setting) or larger FUSE reads
(`max_pages`). Neither is done in v1.

## Agent workload benchmark

`bench/mount/linux/run.sh [--smoke]` runs the workloads of an agent against the mount and
against local disk on the same machine, and prints the slowdown with the server's request
counts per step. It builds a throwaway stack (Postgres with the production profile, s3mock,
the server, one mount, a runner), runs the suite in the runner and tears everything down. The
run lock is `/tmp/agent-fs-bench.lock`, so a second run on the same machine is refused.
`--smoke` uses small fixtures and also checks that every expected step ran.

It needs a Linux host with bash, Docker, `flock` and `pkill`. Never run it on a Mac. Once,
before the local cold `grep -r`, it drops the kernel's caches, which empties the host's page
cache (Postgres's and s3mock's included); the mount's cold run restarts the mount instead.

Scenarios (`BENCH_SCENARIOS`, default all):

- `npm`: `npm ci`, `find node_modules`, `npm install` after a version bump, `npm install` again,
  `rm -rf`, `cp -r` and a second `rm -rf` of `node_modules` (committed lockfiles).
- `git`: `git clone` of a pinned public repository, `git status`, `git checkout`, `rm -rf`.
- `grep`: cold and warm `grep -r`, `find -type f` and `ls -lR` over a knowledge folder.

| Variable | Meaning |
|---|---|
| `BENCH_PG_PROFILE` | `production` (default) or `default`. |
| `BENCH_GATE=1` | Exit non-zero unless the run passes the gate (below). `0` or unset reports only; other values are refused. |
| `BENCH_SCENARIOS` | Comma list of `npm`, `git`, `grep`. |
| `BENCH_KNOWLEDGE_FILES` | Files in the knowledge folder (5000; 200 with `--smoke`). |
| `BENCH_GIT_URL`, `BENCH_GIT_REF`, `BENCH_GIT_REF2` | Another repository and the two refs of its fixture. |
| `BENCH_NPM_CACHE_DIR` | An absolute host folder for the npm cache, kept between runs. |
| `BENCH_NPM_BIN_LINKS=1` | Run npm with bin links. The default adds `--no-bin-links` because the mount has no symlinks yet; this variable goes away with symlink support (`MT4`). |
| `BENCH_S3_BUCKET` | Use this real bucket instead of s3mock. |
| `BENCH_S3_REGION` | Default `us-east-1`. |
| `BENCH_S3_ENDPOINT` | Optional, for an S3-compatible service (path-style). |
| `BENCH_S3_PREFIX` | Default `bench-<random>`, so a run never touches other data. |
| `BENCH_RUNNER_LOCATION` | Where the machine sits, for the report header (real S3 only). |

Real S3 credentials (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`) come
from the environment only. The run does not delete the objects under the prefix; it prints the
`aws s3 rm --recursive` command that does. Run it on a machine in the bucket's region, or the
numbers measure the network.

With `BENCH_GATE=1` the report judges the ratio of mount time to local time:

| Step | Limit |
|---|---|
| `npm ci`, `npm install` after the bump, `git clone` | 5x |
| cold `grep -r` | `max(5x, GREP_GATE_FLOOR)`, `GREP_GATE_FLOOR` = 1 s |
| `rm -rf node_modules`, `cp -r node_modules` | 10x |
| every other step | reported, not gated |

The floor exists because local `grep -r` is short enough that
a pure ratio would gate on timer noise.

A gated step fails the gate when it is over its limit, failed, skipped or missing. Any other step
of the scenarios run that failed or was skipped fails it too, and the report lists those steps
under the gate table. A gate run must also be a `G1` configuration: the `production` Postgres
profile, no `--smoke`, plain npm (`BENCH_NPM_BIN_LINKS=1`), the pinned git fixture (no
`BENCH_GIT_URL`, `BENCH_GIT_REF` or `BENCH_GIT_REF2`) and 5000 knowledge files; otherwise the
verdict names what differs and the run fails.

The header records how the server runs: it connects to Postgres as `postgres`, the tables' owner,
so row-level security is bypassed, and runs with `AGENT_FS_AUTH_MODE=none`. Production uses a
non-owner role and authentication, so their cost is not in these numbers.

Output goes to `target/bench/<UTC timestamp>/`: `steps.jsonl`, `header.json`, `report.md`,
`server.log` and `mount.log`. The exit code is the report's. The `bench-gate` workflow runs the
smoke job on demand and on release-candidate tags, and the gate job on demand only until symlink
support (`MT4`).

## Development

```bash
cargo test                                                     # needs Docker (testcontainers)
cargo test --release -p agent-fs-server --test bench -- --ignored --nocapture   # benchmark
bench/mount/linux/run.sh [--smoke]                             # mount bench, Linux host only
node --test 'bench/mount/suite/test/*.test.mjs'                # its report and log tests, Node 24
```

Without `--release` the benchmark measures a debug server, which is slower and misses the
targets.
