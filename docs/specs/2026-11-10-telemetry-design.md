# Anonymous usage telemetry: design

**Status:** draft, 2026-11-10, awaiting review.
**Work items:** `T1` (see `2026-11-10-v0.1-roadmap.md`).
**Depends on:** `R1`.

## Problem

An open-source project that is self-hosted cannot see whether anyone runs it, which versions are
in use, or roughly how big deployments are. The owner approved a minimal, anonymous, documented
and easy-to-disable usage ping (roadmap, "Telemetry"): the server pings at first start and
weekly, the CLI pings at first run, the mount sends nothing.

Two things in the code shape the design:

- `crates/agent-fs-server/src/telemetry.rs` already exists, and it is observability: tracing,
  OpenTelemetry, Prometheus (`init_tracing`, `metrics_handle`, `OTEL_EXPORTER_OTLP_ENDPOINT`).
  It sends nothing to us. The new code must not share its name or its switches, or "turn off
  telemetry" would mean two things. The new module is `usage_ping` (server) and the user-facing
  word stays "telemetry".
- The server runs as several replicas over one Postgres. `jobs.rs` already solves "one instance
  does the work" with a leader advisory lock; telemetry needs "one ping per deployment", which
  must also survive restarts, so it needs durable state in the database.

## Goals

- At most one `first_start` ping per deployment, ever, and one `heartbeat` per deployment per
  seven days, however many replicas run and however often they restart.
- One `first_run` ping per machine for the CLI.
- The payload holds no path, name, tenant id, principal, file content or audit content, and no
  exact counts.
- Sending never delays or breaks a request, a command or startup. No retry, silent on failure.
- Off with `AGENT_FS_TELEMETRY=off`, a config key, or `DO_NOT_TRACK=1`.
- The README "Telemetry" section lists the exact payload.

## Non-goals

- The mount sends nothing. This includes `agent-fs mount` (the CLI subcommand behind the `mount`
  feature): it is the mount, and takes no part in the CLI's first-run ping.
- The collector. Only its contract is specified here.
- Crash reports, error reports, feature usage, request counts, latency, geography.
- A way to correlate the server's install id with the CLI's. They are separate on purpose.
- Opt-in prompts. The ping is on by default and documented.
- Retries, queues, or a disk buffer for pings that failed.

## Design

### Switches

Telemetry is off when any of these holds, checked in this order and stopping at the first match:

| Switch | Off when |
|---|---|
| `DO_NOT_TRACK` env | set to `1` (the community convention, `consoledonottrack.com`) |
| `AGENT_FS_TELEMETRY` env | `off` (also `0`, `false`, `no`; case-insensitive). Renamed with the product by `R1`. |
| config key `telemetry.enabled` | `false` (server only; `AGENT_FS_TELEMETRY__ENABLED=false` works through the existing `AGENT_FS_*` mapping, but `AGENT_FS_TELEMETRY=off` is the documented form) |

Any other value of the env vars means "on". A key for the endpoint, `telemetry.endpoint`, exists
for tests and for self-hosters who mirror the collector; it has the placeholder default below.

The CLI has no config file, so its switches are the two env vars. The check is one function,
`fn telemetry_enabled(env: &impl Env, config_enabled: bool) -> bool`, in a small shared place
(see "Code layout"), so the server and the CLI cannot disagree.

When off, nothing is sent, no install id is generated and no state row or file is created. If
the user turns it on later, the next start counts as the first.

### What is sent

One JSON `POST` per event. Exactly these fields, nothing else:

| Field | Events | Value |
|---|---|---|
| `schema` | all | `1` |
| `event` | all | `first_start` (server), `heartbeat` (server), `first_run` (CLI) |
| `component` | all | `server` or `cli` |
| `install_id` | all | Random UUID v4, generated locally. Server: one per database. CLI: one per machine and user. |
| `version` | all | `CARGO_PKG_VERSION` of the binary |
| `os` | all | `std::env::consts::OS` (`linux`, `macos`) |
| `arch` | all | `std::env::consts::ARCH` (`x86_64`, `aarch64`) |
| `ee` | all | `false`. A constant for now; the paid edition (item `X1`'s extensions) sets it later. |
| `tenants` | `heartbeat` | Bucket string, see below |
| `files` | `heartbeat` | Bucket string, see below |

Example heartbeat:

```json
{"schema":1,"event":"heartbeat","component":"server",
 "install_id":"3f0c2a52-8d0e-4c53-b8a4-2d51a1f6b9de","version":"0.1.0",
 "os":"linux","arch":"x86_64","ee":false,"tenants":"2-10","files":"10k-100k"}
```

The bucket boundaries, each an exact rule so the code and the README agree:

| `tenants` (estimated) | Label | | `files` (estimated) | Label |
|---|---|---|---|---|
| 0 or 1 | `1` | | fewer than 1,000 | `<1k` |
| 2 to 10 | `2-10` | | 1,000 to 9,999 | `1k-10k` |
| 11 to 100 | `11-100` | | 10,000 to 99,999 | `10k-100k` |
| 101 to 1,000 | `101-1k` | | 100,000 to 999,999 | `100k-1M` |
| more than 1,000 | `1k+` | | 1,000,000 or more | `1M+` |

"Files" means nodes (files, folders and links): the estimate comes from the `nodes` table and
the README says so.

Never sent: paths, file or folder names, tenant ids or external ids, principals, groups, tokens,
the database URL or hostname, the server's address, audit content, error text. The collector
does not store the sender's IP address (contract below); the client adds no identifying header
beyond `User-Agent: agent-fs/<version>`.

### Counts without scanning

The heartbeat must never run `COUNT(*)`: `nodes` and `changes` are large and partitioned (the
baseline report scales to 800k nodes in one tenant). It reads the planner's estimates.

`nodes` is hash-partitioned into 32 partitions (`0001_init.sql`), and `reltuples` of the parent
of a partitioned table is not maintained. The query sums the partitions:

```sql
SELECT coalesce(sum(greatest(c.reltuples, 0)), 0)::bigint
FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid
WHERE i.inhparent = 'nodes'::regclass
```

and for tenants `SELECT greatest(reltuples, 0)::bigint FROM pg_class WHERE oid = 'tenants'::regclass`
(`tenants` is a small plain table, but the same rule keeps the heartbeat one cheap code path).

`reltuples` is `-1` before the first `ANALYZE`, which `greatest(..., 0)` turns into 0, so a
brand-new deployment reports the lowest bucket. The estimates lag by up to an autovacuum
interval; with bucketing that is harmless. The `agent_fs_app` role can read `pg_class` and
`pg_inherits` (they are world-readable catalogs); the queries read no tenant data, so row-level
security is not involved and no tenant context is set.

### Server: first start and the heartbeat schedule

State lives in Postgres, not in a file, so every replica sees the same state and a rescheduled
container (no volume) does not look like a new deployment. A new migration (next free number,
`000N_telemetry_state.sql`):

```sql
CREATE TABLE telemetry_state (
    singleton         BOOLEAN PRIMARY KEY DEFAULT true CHECK (singleton),
    install_id        UUID NOT NULL,
    first_start_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_heartbeat_at TIMESTAMPTZ
);
GRANT SELECT, INSERT, UPDATE ON telemetry_state TO agent_fs_app;
```

One row, no tenant column, no row-level security (it holds nothing about tenants). The table is
created by `agent-fs migrate`; the server never creates tables. A server whose migration has not
run finds no table: the ping logs at `debug` and does nothing (silent failure).

Each ping step is one statement that both decides and claims, so concurrent replicas cannot
both win:

1. **First start.**
   `INSERT INTO telemetry_state (install_id) VALUES ($1) ON CONFLICT DO NOTHING RETURNING install_id`.
   A returned row means this replica created it and sends `first_start`. No row means another
   replica did, or an earlier start did: no first ping.
2. **Heartbeat.**
   `UPDATE telemetry_state SET last_heartbeat_at = now() WHERE last_heartbeat_at IS NULL OR last_heartbeat_at < now() - interval '7 days' RETURNING install_id`.
   A returned row means this replica claimed this week's heartbeat and sends it. The claim
   happens before the send: a failed send is not retried, so a deployment that cannot reach the
   collector pings at most once a week, never in a loop. Time is the database's clock, so
   replicas with skewed clocks agree. The interval is bound as a parameter, not computed inline
   (the row-level security index rule in `jobs.rs`).

The first-start `INSERT` also sets `last_heartbeat_at = now()`, so the first heartbeat is a week
after the first start and not seconds after it.

A background task started in `app::serve` after `build_state` (not in `build_state`, so test
servers built with `build_state`/`serve_on` never ping) runs the two steps at startup and then
every hour: an hourly check costs one cheap `UPDATE` that matches no row. It does not use the
jobs leader lock; the claim statement is the coordination. It is spawned only when telemetry is
on, and stops with the server's graceful shutdown like `jobs`.

### CLI: first run

The install id and the "already pinged" marker are one file:
`<state dir>/agent-fs/install-id`, containing the UUID. The state dir is `$XDG_STATE_HOME`, or
`~/.local/state` when unset, on Linux and macOS alike (one rule, no per-OS branch; the file is
not a config the user edits). `AGENT_FS_STATE_DIR` overrides it, for tests and read-only homes.

The CLI ping runs for any API command, `keys`, `token` and `--help`-less normal invocations; not
for `serve`, `migrate` (the server pings for itself) or `mount` (nothing from the mount). Steps:

1. If telemetry is off, stop.
2. Create the state directory and the file with `create_new` (atomic): if it exists, stop. If
   creating fails (read-only home), stop: no file means no stable id, and a ping on every run
   would be spam.
3. Send `first_run`. The send starts concurrently with the command and is awaited at exit for at
   most 500 ms, then dropped. The command's output and exit code never depend on it.

The file is written before the send, so a failed first ping is not retried on the next run: one
attempt per machine.

### Sending

One small sender is used by both. It does not go in `agent-fs-proto`, which the mount shares.
It lives in the new module `agent_fs_server::usage_ping`: the CLI already depends on
`agent-fs-server` (for `serve`), so it reuses it, and the mount crate does not depend on the
server, so the mount cannot send by construction.

- Client: `reqwest`, already a dependency of the server (JWKS fetch) and the CLI.
- Timeouts: connect 2 s, total 3 s. No retry, no redirects.
- One `POST`, `Content-Type: application/json`, body as above. Any response is ignored; no
  response body is read beyond the status.
- No credentials, no cookies, no proxy changes beyond reqwest's defaults.
- Success logs one line at `info`: `sent anonymous usage ping (first_start); disable with
  AGENT_FS_TELEMETRY=off` with fields `event` only. The CLI writes the same line to stderr only
  when `RUST_LOG`/the tracing filter shows `info`; it does not print to stdout.
- Failure logs at `debug` with the error kind, never the payload or URL parameters. A box with
  no `ca-certificates` fails here silently (the CLI's own client build error for API commands is
  separate and unchanged).
- A panic or error in the ping task is caught at its boundary; it can never fail the process.

### Endpoint and the collector contract

Default URL: `https://telemetry.agent-fs.invalid/v1/ping`, a placeholder (`.invalid` never
resolves, so an unrenamed build sends nothing). `R1` picks the domain; the constant
`DEFAULT_TELEMETRY_URL` changes with it, as does `AGENT_FS_TELEMETRY` (the env name keeps
`agent-fs` until then). Override with `telemetry.endpoint` (server) or
`AGENT_FS_TELEMETRY_ENDPOINT` (both).

The collector (out of scope) must:

- Accept `POST /v1/ping` with the JSON above; answer `204` for any well-formed body, `400`
  otherwise; ignore unknown fields (`schema` versions the payload).
- Store no IP address and no request headers beyond `User-Agent`: no access log with client
  addresses, and no proxy that adds them to stored data.
- Rate-limit per `install_id` and per connection without storing the address long term.
- Publish what it stores: the payload fields only, plus a receive timestamp.

### Code layout

| Where | What |
|---|---|
| `crates/agent-fs-server/src/usage_ping/mod.rs` | `Payload`, the bucket functions (`fn tenants_bucket(u64) -> &'static str`, `fn files_bucket`), `fn telemetry_enabled`, `fn send`. Pure and unit-tested. |
| `.../usage_ping/server.rs` | The `telemetry_state` statements, the count estimates, the hourly task. |
| `crates/agent-fs-server/src/config.rs` | `TelemetryConfig { enabled: bool = true, endpoint: Option<Url> }` under `telemetry`. |
| `crates/agent-fs-cli/src/` | The first-run step, called from `run` for the commands listed above. |
| `migrations/000N_telemetry_state.sql` | The table. |

## Testing

- `usage_ping` unit tests: every bucket boundary (0, 1, 2, 10, 11, 100, 101, 1,000, 1,001;
  999, 1,000, 9,999, 10,000, 99,999, 100,000, 999,999, 1,000,000); `telemetry_enabled` over the
  switch table (each switch alone, `DO_NOT_TRACK=0` stays on, case of `OFF`); the payload
  serializes to exactly the documented field set per event (a golden JSON test, so a new field
  cannot slip in unnoticed).
- `crates/agent-fs-server/tests/it/telemetry.rs` (a module in the `it` binary, using the testkit
  Postgres and a local HTTP listener as the collector via `telemetry.endpoint`):
  - first start sends one `first_start`; a second start against the same database sends none;
  - two simultaneous "replicas" (two tasks calling the claim) produce one ping;
  - the heartbeat fires when `last_heartbeat_at` is older than seven days (set by the test) and
    not otherwise; the claim is made even when the collector is down;
  - with `AGENT_FS_TELEMETRY=off` nothing is sent and `telemetry_state` has no row;
  - estimates: after inserting nodes and `ANALYZE`, the heartbeat reports the right bucket; before
    `ANALYZE` it reports the lowest bucket; no statement in the heartbeat is a `COUNT`
    (the `query_plans` binary pattern is not needed: the SQL constants are asserted by
    `EXPLAIN` to touch only `pg_class`/`pg_inherits`);
  - an unreachable collector (closed port) and a collector that hangs: startup and requests are
    not delayed, and the hang ends within the 3 s timeout;
  - the payload the collector receives contains none of: the tenant external id, a path, the
    database URL (a canary tenant and file are created first).
- `crates/agent-fs-cli` tests: first run creates the file and sends once; the second run sends
  nothing; a read-only state dir sends nothing; `mount` and `serve` never send; `--json` output
  is byte-identical with and without telemetry.
- Existing tests and `docker/mount-e2e` set `AGENT_FS_TELEMETRY=off` through the testkit and the
  e2e compose files, so nothing in CI pings.
- The mount crate has a test (or a `cargo tree`-style assertion in `linux-check.sh`) that
  `agent-fs-mount` does not depend on `agent-fs-server`, keeping "the mount sends nothing" true by
  construction.

## Rollout and compatibility

- On by default, as the owner decided. The first server start after upgrading logs the one
  `info` line the first time it sends, so an operator sees it.
- Rolling deploys are safe: old and new replicas share the table; old replicas do not read it.
- The migration is additive. A server started before the migration does nothing.
- Air-gapped deployments: the ping fails after at most 3 s in the background and logs at
  `debug`; they can set `AGENT_FS_TELEMETRY=off` to avoid the attempt.
- README "Telemetry" section (new, linked from "Configuration"): what is sent (the table and
  example above, verbatim), what is not, when, the three switches, where the install id lives
  (server: the `telemetry_state` table; CLI: the `install-id` file; delete it to reset), the
  endpoint and its no-IP promise, and a note that the mount sends nothing. The Configuration table
  gets the `AGENT_FS_TELEMETRY` row.
- The README text and the code's `Payload` are checked against each other by the golden test:
  the test reads the README's JSON example and compares its keys.

## Open questions

1. **Where the install id lives for the server.** Recommended: Postgres (above), per
   deployment. Alternative: a file next to the config, which breaks with several replicas and
   with containers that have no volume.
2. **Ping at first run for read-only CLI uses such as `--help`.** Recommended: no ping for
   `--help` and `--version`; ping on the first real command.
3. **The CLI's wait at exit (500 ms).** Recommended: keep it; without it the process often ends
   before the request leaves. Drop it if the owner prefers zero added latency, at the cost of
   losing many first-run pings.
4. **`R1` dependency.** The code can be written and tested before `R1` with the placeholder URL
   (an unrenamed build sends nothing). Recommended: keep `T1` after `R1` as the roadmap says, so
   the env name and the domain are set once; no change to the roadmap unless the owner wants `T1`
   earlier.
