# Configuration and production setup

Back to the [docs index](README.md).

## Install

The server ships as a multi-arch image (amd64 and arm64), tagged with the version and `latest`.
Pin the version in production (`X.Y.Z` is the release you run, from the
[releases page](https://github.com/mindmount-ai/mindmount/releases)):

```bash
docker pull ghcr.io/mindmount-ai/mindmount-server:X.Y.Z
docker run --rm ghcr.io/mindmount-ai/mindmount-server:X.Y.Z --version
```

Its entrypoint is `mindmount-server` and its default command `serve`, so `migrate`, `keys` and
`token` run from the same image. On Kubernetes, use the [Helm chart](deploy/kubernetes.md).
The `mindmount` CLI and mount come as [release archives](../../README.md#install) and as the
image `ghcr.io/mindmount-ai/mindmount`. To build either from source, see
[Contributing](../../CONTRIBUTING.md).

## Configuration

`mindmount-server serve --config mindmount.toml` (or `MINDMOUNT_CONFIG`). Every key can be overridden
with `MINDMOUNT_*` env vars, `__` separating nested keys:

| Variable | Key | Notes |
|---|---|---|
| `MINDMOUNT_DATABASE_URL` | `database_url` | The server's (non-owner) login role. |
| `MINDMOUNT_AUTH__MODE` | `auth.mode` | `jwt` (default) or `none`. |
| `MINDMOUNT_LISTEN_ADDR` | `listen_addr` | Default `0.0.0.0:7070`. |
| `MINDMOUNT_METRICS_LISTEN_ADDR` | `metrics_listen_addr` | Prometheus `/metrics`. Default `0.0.0.0:9464`; keep it off the public network. |
| `MINDMOUNT_BLOBS__BUCKET` | `blobs.bucket` | Also `BACKEND`, `REGION`, `ENDPOINT`, `FORCE_PATH_STYLE`, `PREFIX`. |
| `MINDMOUNT_LIMITS__*` | `limits.*` | Size, batch and search limits, for example `max_subtree_nodes` (100000), the most nodes a folder delete or move may touch before it answers `413`. All are per instance, `db_max_connections` (32) included. `[limits.history]` `max_restore_files` (1,000) caps a folder restore. |
| `MINDMOUNT_JOBS__*` | `jobs.*` | `ENABLED`, `MAINTENANCE_INTERVAL_SECS` (300), `OBJECT_DELETE_INTERVAL_SECS` (60), `IDEMPOTENCY_RETENTION_SECS` (86400). |
| `MINDMOUNT_FEED__*` | `feed.*` | The change feed, per instance: `MAX_CONNECTIONS` (10000; 0 refuses every feed), `MAX_FOLDERS` (2000 per feed), `CHECK_INTERVAL_MS` (250), `IDLE_SECS` (20), `CONNECTION_AGE_MIN_SECS` (600), `CONNECTION_AGE_MAX_SECS` (900), `CHECK_ROW_LIMIT` (50000: a check that would read more rows starts every feed over from a fresh snapshot) and `CHECK_STATEMENT_TIMEOUT_MS` (1000: how long one statement of a check may run). |
| `MINDMOUNT_SHUTDOWN_DRAIN_SECS` | `shutdown_drain_secs` | Default 5, may be 0. After SIGTERM the instance keeps serving this long with `/ready` at 503, then stops. |
| `MINDMOUNT_MIGRATE_DATABASE_URL` | — | Owner role for `mindmount-server migrate`. |
| `MINDMOUNT_LOG_FORMAT` | — | `json` for JSON logs. |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | — | Exports traces over OTLP when set. |

See `mindmount.example.toml` for a full file.

The server image runs as the non-root uid/gid 10001, so bind-mounted config and key files must be
readable by it.

## Production setup

Postgres 17+ built with lz4 (the official images, RDS and Cloud SQL are): file content kept in
Postgres is compressed with lz4. Suggested: `wal_compression = lz4`, a Postgres setting that
compresses full-page images in the write-ahead log.

1. **Database roles.** Run migrations as an owner role:
   `mindmount-server migrate --database-url postgres://owner@…`. The migration creates the
   `mindmount_app` group role. The server connects as a separate login role that is a member
   of it and does *not* own the tables. Row-level security is enabled but not forced, so a
   table owner (or a `BYPASSRLS` role, or a superuser) bypasses it, and tenant isolation then
   rests on the application alone. The server logs a warning at startup when its role
   bypasses row-level security.

   ```sql
   CREATE ROLE mindmount_server LOGIN PASSWORD '…' IN ROLE mindmount_app;
   ```

2. **Lock table.** Writes take one transaction-scoped advisory lock per path: the written
   path exclusively and every ancestor folder shared, all in one statement in a global path
   order. A single-file write, move, link or ACL change needs only a few dozen. A
   `POST /v1/batch` needs one per distinct path across its items, roughly
   `items × (ancestor folders not shared with other items + 1)`, plus a few hundred relation
   locks. Measured on stock Postgres with 1,000-item batches holding their locks: the
   first row by `two_npm_like_batches_fit_stock_postgres` (`tests/it/batch.rs`), two
   batches at once; the second once, by a one-off run of the same measurement that is not
   kept as a test:

   | Batch | Advisory locks per batch |
   |---|---|
   | 1,000 files of an `npm ci` (100 packages in one `node_modules`) | 1,203 |
   | 1,000 files, each 5 folders deep in its own chain (worst case) | 5,002 |

   Postgres sizes its shared lock table as `max_locks_per_transaction × (backend slots +
   max_prepared_transactions)`, where the backend slots are `max_connections` plus the
   autovacuum workers, background workers and WAL senders: about 7,800 entries with the
   Postgres 17 defaults (64 × 122). Two `npm ci` batches at once (2,406) fill less than half of
   it, even counted against `max_connections` alone (6,400). Size it for your peak of
   concurrent worst-case batches, about 5,000 entries for each writer that sends one:
   `max_locks_per_transaction ≥ 5,000 × writers / max_connections`, for example 256 with
   100 connections for four at once. Two worst-case batches at once (10,004) held on the
   stock test container only because a full lock table borrows from Postgres's unallocated
   shared memory, which other uses share and nothing reserves; once that runs out, a batch
   fails with "out of shared memory".

3. **Object storage.** S3-compatible bucket; credentials come from the standard AWS chain
   (env vars, IAM role / IRSA). Every object is written with one plain `PUT`, so the bucket
   needs no lifecycle rule. `mindmount-server chunks check [--tenant <database id>]
   [--queue-orphans]` lists a tenant's chunk objects and reports the ones no file, version,
   pending upload or queued delete holds (orphans) and the chunks a file or version holds whose
   object is gone (missing). It prints one JSON line per finding and a summary, logs to stderr,
   and exits 0 when nothing is found, 1 when anything is reported and 2 when the check failed.
   `--queue-orphans` only queues the orphans for the delete worker, which checks each id again
   before it deletes an object.

4. **Background jobs** run inside `serve`: `maintenance` (history expiry and idempotency-key
   prune, every `jobs.maintenance_interval_secs`, 5 min) and `object_deletes` (deletes the S3
   objects of chunks no file or version holds any more, after a grace of one hour, checking each
   chunk id first, and retries failures with backoff; every `jobs.object_delete_interval_secs`, 60 s). Each instance checks every 30 s whether a job is
   due; the last finish of each job is a row in the `job_runs` table, so the schedule is shared
   and survives restarts. A job runs on one instance at a time: the instance that runs it holds
   that job's Job lock, a Postgres transaction-scoped advisory lock, for the whole run.
   `jobs.enabled = false` keeps one instance from running jobs; the others still do.

   The Job lock's transaction can end before the run does (the connection breaks, or a
   timeout ends it: Postgres `idle_in_transaction_session_timeout` or `transaction_timeout`,
   PgBouncer `idle_transaction_timeout`, a network device that drops idle connections). The run
   goes on and still records its finish, but another instance may start the same job, so two
   runs overlap until the first ends. Every job is safe to run twice at once. Set those
   timeouts longer than the longest job run, or accept the overlap.

5. **Several instances.** Run two or more `mindmount-server serve` behind a load balancer on one
   Postgres database and one bucket; no instance keeps state another needs, and a tenant
   settings change is seen by every instance at once.
   - Use the same config and the same JWT issuers on every instance.
   - Run `mindmount-server migrate` once, connected directly to Postgres, before starting new code.
     `serve` never migrates.
   - Migration `0003_executable_files.sql` changes what a function of the change feed returns. An
     instance still running the old version may fail its feed checks from then on (mounts check
     for changes every second meanwhile), so restart every instance soon after it.
   - Limits are per instance. **Connections:** N × `limits.db_max_connections`, plus room for
     `migrate` and admin sessions, must stay at or below Postgres `max_connections`;
     otherwise put PgBouncer in front. With jobs enabled, `limits.db_max_connections` must be
     at least 3 (checked at start): each of the two jobs holds one connection for its Job
     lock, and they can run at the same time, plus one for a run's queries. **Lock table:**
     the `max_locks_per_transaction` rule in item 2 counts the batches running at once across
     all instances, so its peak grows with N; PgBouncer does not change it.
   - PgBouncer: `serve` works through PgBouncer 1.21+ in transaction mode with
     `max_prepared_statements` set (sqlx uses named prepared statements). `migrate` takes a
     session advisory lock, so it connects to Postgres directly.
   - Point the load balancer's health check at `/ready`, not `/health`. On SIGTERM `/ready`
     turns 503, every response carries `Connection: close`, the job loops stop, and after
     `shutdown_drain_secs` the instance stops accepting connections and finishes in-flight
     requests. The drain plus the longest in-flight request must fit in the orchestrator's
     grace period (Kubernetes `terminationGracePeriodSeconds`, 30 s by default). A running job
     gets 20 s from SIGTERM, then is aborted and stays due for another instance.
   - Scrape `/metrics` on every instance; the counters and histograms add up.

6. **Slow clients.** A request body that sends nothing for `limits.body_idle_timeout_secs`
   (60) fails with 400; a long upload that keeps sending is never cut. A large upload waits
   at most `limits.upload_slot_wait_secs` (30) for one of `limits.large_upload_concurrency`
   slots, then gets 503 with `Retry-After`. `batch` and `edit` read their whole body
   before they run; at most `limits.buffered_body_concurrency` (8) of them run at once per
   server, and the next waits up to `limits.buffered_body_wait_secs` (10) for its turn, then
   gets 503 with `Retry-After` and `x-mindmount-not-started: true`. The client sends such a
   request again after at least its `Retry-After` (up to 5 s), and waits up to 60 s for an
   `edit` or `batch` answer.

7. **Reverse proxy.** A proxy in front of the server must let a request body of at least
   72 MiB through: a `POST /v1/batch` carries up to 64 MiB of put bodies (`BATCH_MAX_BYTES`)
   plus up to 8 MiB for its item list and part headers (`BATCH_OVERHEAD_BYTES`). nginx allows
   1 MiB by default; set at least `client_max_body_size 72m;` (a `PUT` of a large file needs
   up to `limits.max_file_bytes`). A smaller limit refuses large batches with `413`.

8. **Observability.** Prometheus metrics at `/metrics` on `metrics_listen_addr` (default
   `0.0.0.0:9464`), not on the API port. The endpoint is unauthenticated: expose that port only
   to your scraper. Set `OTEL_EXPORTER_OTLP_ENDPOINT` to export traces.

9. **Agents, root and executable files.** An agent with write access can make a script
   executable, and it then runs on every machine that mounts the folder, as the user who starts
   it. Run agents as a normal user, and use `mindmount mount --no-exec` on machines where an
   administrator works as root. It refuses `./run.sh`, not `bash run.sh`
   (see [Executable files](mount.md#executable-files)).
