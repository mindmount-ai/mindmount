# agent-fs

A multi-tenant file service for AI agents. Files, folders, and links live in Postgres and
S3-compatible storage behind one HTTP API that enforces per-path permissions, keeps an audit
log of every change, and snapshots content where you ask it to.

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
  RS256. A token naming an unknown key id triggers a JWKS refetch, at most once every 30 s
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
`apps/agent-fs`:

```bash
docker compose up -d postgres s3
agent-fs migrate --database-url postgres://postgres:postgres@localhost:5433/agent_fs
docker compose exec postgres psql -U postgres -d agent_fs \
  -c "CREATE ROLE agent_fs_server LOGIN PASSWORD 'change-me' IN ROLE agent_fs_app"
agent-fs keys generate --out ./dev-keys
AWS_ACCESS_KEY_ID=dev AWS_SECRET_ACCESS_KEY=dev agent-fs serve --config agent-fs.example.toml &

export AGENT_FS_TOKEN=$(agent-fs token mint --key ./dev-keys/issuer.key \
  --tenant demo --sub alice --scope "fs:read fs:write fs:admin")
curl -H "Authorization: Bearer $AGENT_FS_TOKEN" -T Cargo.toml localhost:7070/v1/files/docs/cargo.toml
agent-fs ls /docs                      # the CLI reads AGENT_FS_TOKEN
```

A new tenant's root carries no ACL entries, so only `fs:admin` tokens can use it until an
admin grants access (`PUT /v1/acl`). Run `cargo run -p agent-fs-cli --` where `agent-fs`
is not installed.

## Concepts

- **Folders are implicit**: they exist while something is under them.
- **Anchors** are explicit folder rows that carry an ACL, a snapshot policy, or are link targets.
- **ACL**: the nearest carrier (anchor or file) decides; entries name a `user`, `group`, or the
  whole `tenant`. A carrier with no entries is admin-only.
- **Links** (admin-only) point at a file or folder. Access is checked on the target. Search
  follows a link only when it was created with `traverse: true`.
- **History**: every change is in the audit log (`/v1/changes`); content snapshots are kept
  under anchors with `snapshots: true` and pruned by tenant retention settings. A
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
- `PUT`, `DELETE`, `POST /v1/move` and appends accept `Idempotency-Key: <uuid>`. A retry
  with the same key after a lost response gets the first attempt's result (kept 24 h,
  `jobs.idempotency_retention_secs`).
- `POST /v1/files/{path}?append` with `If-Match` adds the body to the end of that version.
- `POST /v1/move` with `overwrite: true` and `target_if_match` replaces the destination only
  while it is still that version.
- `POST /v1/read-batch` prefix mode pages with `cursor` (the previous response's
  `next_cursor`), caps inline content with `inline_max_bytes` (`0`: metadata only), and with
  `include_links_and_anchors` also returns links and readable anchors.

Outside `/v1`: `/health` and `/metrics`.

## Configuration

`agent-fs serve --config agent-fs.toml` (or `AGENT_FS_CONFIG`). Every key can be overridden
with `AGENT_FS_*` env vars, `__` separating nested keys:

| Variable | Key | Notes |
|---|---|---|
| `AGENT_FS_DATABASE_URL` | `database_url` | The server's (non-owner) login role. |
| `AGENT_FS_AUTH_MODE` | `auth.mode` | `jwt` (default) or `none`. |
| `AGENT_FS_LISTEN_ADDR` | `listen_addr` | Default `0.0.0.0:7070`. |
| `AGENT_FS_BLOBS__BUCKET` | `blobs.bucket` | Also `BACKEND`, `REGION`, `ENDPOINT`, `FORCE_PATH_STYLE`, `PREFIX`. |
| `AGENT_FS_LIMITS__*` | `limits.*` | Size, batch and search limits. |
| `AGENT_FS_JOBS__*` | `jobs.*` | `ENABLED`, `INTERVAL_SECS` (300), grace periods, `IDEMPOTENCY_RETENTION_SECS` (86400). |
| `AGENT_FS_MIGRATE_DATABASE_URL` | — | Owner role for `agent-fs migrate`. |
| `AGENT_FS_LOG_FORMAT` | — | `json` for JSON logs. |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | — | Exports traces over OTLP when set. |

See `agent-fs.example.toml` for a full file.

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

3. **Object storage.** S3-compatible bucket; credentials come from the standard AWS chain
   (env vars, IAM role / IRSA). Install the abort-incomplete-uploads lifecycle rule once:
   `agent-fs migrate --database-url … --s3-lifecycle --config agent-fs.toml`.

4. **Background jobs** (blob sweeps, snapshot retention) run inside `serve`; one instance at
   a time holds the Postgres advisory lock that elects the runner. The snapshot retention
   pass ranks all of a tenant's snapshots on every tick, so its cost grows with the snapshot
   count.

5. **Observability.** Prometheus metrics at `/metrics`; set `OTEL_EXPORTER_OTLP_ENDPOINT` to
   export traces. `/metrics` is unauthenticated and served on the API port: restrict it with
   a network policy, or keep it off the public ingress.

## Performance

`cargo test --release -p agent-fs-server --test bench -- --ignored --nocapture` seeds one
tenant with 110,000 files (22,000 folders) and 20 neighbour tenants in the same partition,
then times requests over loopback HTTP. The targets are steady-state: before sampling, the
benchmark opens every pooled database connection and sends each kind of request across all
of them, and every request is built before its timer starts. Results on an Apple-silicon Mac
with Postgres in Docker Desktop (database round trip ≈ 0.28 ms), release build, two runs
(the slower one shown):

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

## Development

```bash
cargo test                                                     # needs Docker (testcontainers)
cargo test --release -p agent-fs-server --test bench -- --ignored --nocapture   # benchmark
```

Without `--release` the benchmark measures a debug server, which is slower and misses the
targets.
