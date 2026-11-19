//! Server-side latency targets from the spec, over loopback HTTP, against one tenant with
//! 110k files and neighbour tenants in its hash partition. Also reports the advisory-lock
//! volume of 1,000-item batches, which sizes `max_locks_per_transaction`.

#![expect(clippy::print_stdout, reason = "the benchmark prints its report")]

#[allow(dead_code)] // this binary uses a few of the shared helpers
mod common;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use common::{Actor, TestApp, env, neighbour_roots_sql, p};
use futures::future::join_all;
use mindmount_proto::api::{BatchResponse, GrepOutput, GrepRequest};
use mindmount_proto::path::FsPath;
use reqwest::multipart::{Form, Part};
use reqwest::{Method, Request, RequestBuilder};

const SEEDED_FILES: i64 = 110_000;
const NEIGHBOURS: i64 = 20;
const FILES_PER_NEIGHBOUR: i64 = 5_000;
const POINT_SAMPLES: usize = 200;
const SMALL_BINARY_BYTES: usize = 4 * 1024;
const LIST_SAMPLES: usize = 50;
const GREP_SAMPLES: usize = 5;
const WARM_UP_WAVES: usize = 3;
/// Rounds of untimed warm-up batches, apart from the timed and the lock-measuring ones.
const WARM_UP_ROUND: usize = 100;
const BATCH_ROUNDS: usize = 3;
const BATCH_ITEMS: usize = 1_000;
const SHALLOW_BATCH_FOLDERS: usize = 50;
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(1);

/// The tenant under test, as a seeding set.
const TENANT: &str = "(SELECT $1::uuid AS t)";
/// The neighbour tenants, as a seeding set.
const NEIGHBOUR_TENANTS: &str =
    "(SELECT tenant_id AS t FROM nodes WHERE tenant_id <> $1 AND path = '/')";

/// `files` inline files of about 1,320 bytes per tenant in `tenants` (a subquery with column `t`),
/// five per folder under `/kb/companies`; every 500th one contains "pricing tiers".
fn seed_files_sql(tenants: &str, files: i64) -> String {
    format!(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content_text,
                            content_hash, size_bytes, created_by, modified_by)
         SELECT st.t, '/kb/companies/c' || (i / 5) || '/doc' || i || '.md', 'file',
                (SELECT r.id FROM nodes r WHERE r.tenant_id = st.t AND r.path = '/'),
                f.body, sha256(int8send(i)), octet_length(f.body), 's', 's'
         FROM {tenants} st CROSS JOIN generate_series(1, {files}) i
              CROSS JOIN LATERAL (SELECT repeat(md5(i::text) || ' ', 40)
                  || CASE WHEN i % 500 = 0 THEN ' pricing tiers ' ELSE '' END AS body) f"
    )
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "`pct` is in `0..=1`, so the index is in `0..samples.len()`"
)]
fn percentile(samples: &mut [Duration], pct: f64) -> Duration {
    samples.sort();
    samples[((samples.len() as f64 - 1.0) * pct).round() as usize]
}

/// Builds `runs` requests (bodies serialized) before any is timed.
fn build(runs: usize, mut make: impl FnMut(usize) -> RequestBuilder) -> Vec<Request> {
    (0..runs).map(|i| make(i).build().unwrap()).collect()
}

/// Sends `request` and reads the whole body; the response must be a success.
async fn execute(app: &TestApp, request: Request) {
    let response = app.client.execute(request).await.expect("request failed");
    assert!(response.status().is_success(), "{}", response.status());
    response.bytes().await.unwrap();
}

/// Times each request, one after another; building them is not timed.
async fn time(app: &TestApp, requests: Vec<Request>) -> Vec<Duration> {
    let mut samples = Vec::with_capacity(requests.len());
    for request in requests {
        let started = Instant::now();
        execute(app, request).await;
        samples.push(started.elapsed());
    }
    samples
}

/// Sends the requests all at once, so they spread over the pooled connections.
async fn send_together(app: &TestApp, requests: Vec<Request>) {
    join_all(requests.into_iter().map(|request| execute(app, request))).await;
}

/// The spec targets are steady-state: opens every pooled database connection, then sends
/// each kind of request in waves as wide as the pool, so each connection has prepared the
/// statements before sampling starts.
async fn warm_up(app: &TestApp, kinds: &[&dyn Fn(usize) -> RequestBuilder]) {
    let connections = app.state.config.limits.database.db_max_connections as usize;
    let opened = join_all((0..connections).map(|_| app.state.db.pool().acquire())).await;
    assert!(opened.iter().all(Result::is_ok));
    drop(opened);
    for _ in 0..WARM_UP_WAVES {
        for kind in kinds {
            send_together(app, build(connections, kind)).await;
        }
    }
}

fn doc_path(i: usize) -> String {
    let n = (i * 523) % usize::try_from(SEEDED_FILES).unwrap() + 1;
    format!("/kb/companies/c{}/doc{n}.md", n / 5)
}

/// 1,000 files in 50 shared folders, two levels below the root.
fn shallow_batch_path(round: usize, i: usize) -> String {
    format!("/bench/r{round}/f{}/doc{i}.md", i % SHALLOW_BATCH_FOLDERS)
}

/// 1,000 files, each in its own chain of four folders: the most ancestors per item.
fn deep_batch_path(round: usize, i: usize) -> String {
    format!("/deep/r{round}/p{i}/q/r/s/doc.md")
}

fn batch_paths(round: usize, path_of: fn(usize, usize) -> String) -> Vec<FsPath> {
    (0..BATCH_ITEMS).map(|i| p(&path_of(round, i))).collect()
}

/// A `POST /v1/batch` form of one small put per path, each body part named by its index.
fn batch_form(paths: Vec<FsPath>) -> Form {
    let items: Vec<serde_json::Value> = paths
        .iter()
        .enumerate()
        .map(|(i, path)| serde_json::json!({"op": "put", "path": path, "body": i.to_string()}))
        .collect();
    let mut form = Form::new().part(
        "items",
        Part::text(serde_json::json!({ "items": items }).to_string())
            .mime_str("application/json")
            .expect("a valid media type"),
    );
    for i in 0..paths.len() {
        let body = Part::bytes(format!("batch doc {i}").into_bytes())
            .mime_str("application/octet-stream")
            .expect("a valid media type");
        form = form.part(i.to_string(), body);
    }
    form
}

/// `lock_paths` takes one advisory lock per distinct path, all in one statement: every
/// item's path (exclusive) and every ancestor (shared).
fn advisory_locks_taken(paths: &[FsPath]) -> usize {
    let mut locked = BTreeSet::new();
    for path in paths {
        locked.insert(path.as_str().to_owned());
        locked.extend(path.ancestors().iter().map(|a| a.as_str().to_owned()));
    }
    locked.len()
}

struct LockPeak {
    advisory: i64,
    all: i64,
}

/// Runs `work` while polling `pg_locks` from another connection, and returns the peak
/// number of advisory locks and of all lock-table entries held by other sessions.
async fn with_lock_peak<T>(work: impl Future<Output = T>) -> (T, LockPeak) {
    let pool = sqlx::PgPool::connect(&env().admin_db_url).await.unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let sampler = tokio::spawn({
        let done = done.clone();
        async move {
            let mut peak = LockPeak {
                advisory: 0,
                all: 0,
            };
            while !done.load(Ordering::Relaxed) {
                let (advisory, all): (i64, i64) = sqlx::query_as(
                    "SELECT count(*) FILTER (WHERE locktype = 'advisory'), count(*)
                     FROM pg_locks WHERE pid <> pg_backend_pid()",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                peak.advisory = peak.advisory.max(advisory);
                peak.all = peak.all.max(all);
                tokio::time::sleep(LOCK_POLL_INTERVAL).await;
            }
            pool.close().await;
            peak
        }
    });
    let output = work.await;
    done.store(true, Ordering::Relaxed);
    (output, sampler.await.unwrap())
}

/// The p50 of one `SELECT 1` from the test process to Postgres: the floor under every
/// statement the server sends, such as each advisory-lock statement of a batch.
async fn database_round_trip_p50() -> Duration {
    let pool = sqlx::PgPool::connect(&env().app_db_url).await.unwrap();
    let mut samples = Vec::with_capacity(POINT_SAMPLES);
    for _ in 0..POINT_SAMPLES {
        let started = Instant::now();
        sqlx::query("SELECT 1").execute(&pool).await.unwrap();
        samples.push(started.elapsed());
    }
    pool.close().await;
    percentile(&mut samples, 0.5)
}

async fn server_setting(name: &str) -> String {
    let pool = sqlx::PgPool::connect(&env().admin_db_url).await.unwrap();
    let value = sqlx::query_scalar("SELECT current_setting($1)")
        .bind(name)
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    value
}

struct BatchLocks {
    name: &'static str,
    locks_taken: usize,
    peak: LockPeak,
}

/// One untimed batch (round `round`) while sampling the lock table.
async fn measure_batch_locks(
    app: &TestApp,
    name: &'static str,
    round: usize,
    path_of: fn(usize, usize) -> String,
) -> BatchLocks {
    let paths = batch_paths(round, path_of);
    let locks_taken = advisory_locks_taken(&paths);
    let request = app
        .root()
        .request(Method::POST, "/v1/batch")
        .multipart(batch_form(paths));
    let (response, peak) = with_lock_peak(request.send()).await;
    let response = response.unwrap();
    assert!(response.status().is_success(), "{}", response.status());
    let answer: BatchResponse = response.json().await.unwrap();
    assert!(
        answer.items.iter().all(|item| item.status == 201),
        "every put creates its file"
    );
    BatchLocks {
        name,
        locks_taken,
        peak,
    }
}

#[tokio::test]
#[ignore = "benchmark: cargo test --release -p mindmount-server --test bench -- --ignored --nocapture --test-threads=1"]
async fn server_side_targets() {
    let app = TestApp::spawn_open().await;
    app.owner_sql(&neighbour_roots_sql(NEIGHBOURS)).await;
    app.owner_sql(&seed_files_sql(NEIGHBOUR_TENANTS, FILES_PER_NEIGHBOUR))
        .await;
    app.owner_sql(&seed_files_sql(TENANT, SEEDED_FILES)).await;
    app.owner_raw("ANALYZE nodes;").await;

    let stat_request = |i: usize| {
        app.root()
            .request(Method::GET, "/v1/stat")
            .query(&[("path", doc_path(i))])
    };
    let read_request = |i: usize| {
        app.root()
            .request(Method::GET, &Actor::file_url(&doc_path(i)))
    };
    let small_binary = vec![0xff_u8; SMALL_BINARY_BYTES];
    let binary_path = |prefix: &str, i: usize| Actor::file_url(&format!("/bin/{prefix}{i}.bin"));
    let binary_write_request = |i: usize| {
        app.root()
            .request(Method::PUT, &binary_path("b", i))
            .body(small_binary.clone())
    };
    let binary_warm_up_write = |i: usize| {
        app.root()
            .request(Method::PUT, &binary_path("w", i))
            .body(small_binary.clone())
    };
    let binary_read_request = |i: usize| app.root().request(Method::GET, &binary_path("b", i));
    let list_request = |_: usize| {
        app.root()
            .request(Method::GET, "/v1/list")
            .query(&[("path", "/kb/companies"), ("limit", "100")])
    };
    let grep = GrepRequest {
        path: p("/kb"),
        pattern: "pricing tiers".into(),
        fixed: true,
        case_insensitive: false,
        include_glob: None,
        output: GrepOutput::Files,
        context_lines: 0,
        limit: Some(1_000),
    };
    let grep_request = |_: usize| app.root().request(Method::POST, "/v1/grep").json(&grep);
    let batch = |round: usize, path_of: fn(usize, usize) -> String| {
        app.root()
            .request(Method::POST, "/v1/batch")
            .multipart(batch_form(batch_paths(round, path_of)))
    };

    // The first request of each kind, on a fresh pool: reported, not held to the targets.
    let cold = [
        ("stat", time(&app, build(1, stat_request)).await[0]),
        ("inline read", time(&app, build(1, read_request)).await[0]),
        ("list", time(&app, build(1, list_request)).await[0]),
    ];
    warm_up(
        &app,
        &[
            &stat_request,
            &read_request,
            &list_request,
            &grep_request,
            &binary_warm_up_write,
        ],
    )
    .await;
    for path_of in [shallow_batch_path, deep_batch_path] {
        time(&app, vec![batch(WARM_UP_ROUND, path_of).build().unwrap()]).await;
    }

    let mut stat = time(&app, build(POINT_SAMPLES, stat_request)).await;
    let mut read = time(&app, build(POINT_SAMPLES, read_request)).await;
    let mut binary_writes = time(&app, build(POINT_SAMPLES, binary_write_request)).await;
    let mut binary_reads = time(&app, build(POINT_SAMPLES, binary_read_request)).await;
    let mut list = time(&app, build(LIST_SAMPLES, list_request)).await;
    let mut grep_runs = time(&app, build(GREP_SAMPLES, grep_request)).await;
    let mut shallow_batches = time(
        &app,
        build(BATCH_ROUNDS, |round| batch(round, shallow_batch_path)),
    )
    .await;
    let mut deep_batches = time(
        &app,
        build(BATCH_ROUNDS, |round| batch(round, deep_batch_path)),
    )
    .await;
    let lock_rows = [
        measure_batch_locks(&app, "batch 1000", BATCH_ROUNDS, shallow_batch_path).await,
        measure_batch_locks(&app, "batch 1000 deep", BATCH_ROUNDS, deep_batch_path).await,
    ];

    let rows = [
        (
            "stat",
            percentile(&mut stat, 0.5),
            percentile(&mut stat, 0.99),
        ),
        (
            "inline read",
            percentile(&mut read, 0.5),
            percentile(&mut read, 0.99),
        ),
        (
            "list first page (22k children)",
            percentile(&mut list, 0.5),
            percentile(&mut list, 0.99),
        ),
        (
            "literal grep over 110k",
            percentile(&mut grep_runs, 0.5),
            percentile(&mut grep_runs, 0.99),
        ),
        (
            "batch 1000",
            percentile(&mut shallow_batches, 0.5),
            percentile(&mut shallow_batches, 0.99),
        ),
        (
            "batch 1000 deep",
            percentile(&mut deep_batches, 0.5),
            percentile(&mut deep_batches, 0.99),
        ),
        (
            "small binary write (4 KiB)",
            percentile(&mut binary_writes, 0.5),
            percentile(&mut binary_writes, 0.99),
        ),
        (
            "small binary read (4 KiB)",
            percentile(&mut binary_reads, 0.5),
            percentile(&mut binary_reads, 0.99),
        ),
    ];
    println!("{:<34} {:>10} {:>10}", "operation", "p50", "p99");
    for (name, p50, p99) in &rows {
        println!("{name:<34} {p50:>10.2?} {p99:>10.2?}");
    }
    println!("\n{:<34} {:>10}", "cold first request", "time");
    for (name, elapsed) in &cold {
        println!("{name:<34} {elapsed:>10.2?}");
    }
    println!(
        "\ndatabase round trip p50 = {:.2?}, max_locks_per_transaction = {}, max_connections = {}",
        database_round_trip_p50().await,
        server_setting("max_locks_per_transaction").await,
        server_setting("max_connections").await
    );
    println!(
        "{:<34} {:>16} {:>15} {:>15}",
        "batch", "advisory locks", "peak advisory", "peak pg_locks"
    );
    for locks in &lock_rows {
        println!(
            "{:<34} {:>16} {:>15} {:>15}",
            locks.name, locks.locks_taken, locks.peak.advisory, locks.peak.all
        );
    }

    let targets = [
        ("stat p99", rows[0].2, Duration::from_millis(10)),
        ("inline read p99", rows[1].2, Duration::from_millis(10)),
        ("list p50", rows[2].1, Duration::from_millis(5)),
        ("grep p50", rows[3].1, Duration::from_millis(500)),
        ("batch p50", rows[4].1, Duration::from_millis(300)),
    ];
    let missed: Vec<String> = targets
        .iter()
        .filter(|(_, measured, target)| measured >= target)
        .map(|(name, measured, target)| format!("{name} {measured:.2?} (target < {target:?})"))
        .collect();
    assert!(missed.is_empty(), "missed targets: {}", missed.join(", "));
}

// --- the change feed's check (spec `docs/specs/2026-11-16-change-feed.md`, "Cost of a check") --

/// Tenants with a root; the hubs below subscribe one folder in the first 1, 1,000 or all of
/// them, each with its own caller.
const FEED_TENANTS: usize = 10_000;
const SUBSCRIBED_TENANT_COUNTS: [usize; 3] = [1, 1_000, FEED_TENANTS];
/// The hub of the long-transaction case.
const LONG_TRANSACTION_HUB: usize = 1_000;
/// Tenants whose files change in the 1,000-changes case; the first tenants of the list.
const WRITER_TENANTS: usize = 100;
const FILES_PER_WRITER: usize = 25;
/// Tenants with no subscription that write in the long-transaction case; the last tenants of
/// the list, so never in a hub.
const UNSUBSCRIBED_WRITERS: usize = 50;
/// Committed transactions of one change per tenant before measuring, so every partition of
/// `changes` holds rows and `xid` many values.
const HISTORY_ROUNDS: usize = 10;
/// 1,000 changes a second at the 250 ms check interval.
const ROWS_PER_CHECK: usize = 250;
const MEASURED_CHECKS: usize = 100;
/// Untimed checks after the pool's connections are warm, so each has run a check's
/// statements a few times and settled its plans.
const WARM_UP_CHECKS: usize = 40;
const NO_CHANGE_BUDGET: Duration = Duration::from_millis(2);
/// One transaction held open across many checks, nothing else written: owner decision,
/// 2026-11-17. The open transaction must cost nothing beyond a check with no changes.
const HELD_OPEN_BUDGET: Duration = Duration::from_millis(2);
/// One transaction held open while other tenants write: owner decision, 2026-11-17. Each check
/// also reads the `ROWS_PER_CHECK` new rows of the unsubscribed tenants.
const HELD_OPEN_WITH_WRITES_BUDGET: Duration = Duration::from_millis(3);
/// 1,000 changes a second over 100 groups: owner decision, 2026-11-17. About 0.44 ms per group
/// is spent inside Postgres, reading the group's paths under its tenant's row-level security.
const CHANGES_BUDGET: Duration = Duration::from_millis(75);
/// The subscribed folder: the writers' files are in it.
const WATCHED_FOLDER: &str = "/w";
/// A tenant holding most of its partition: rounds of rows, one transaction each.
const LARGE_TENANT_ROUNDS: usize = 30;
const LARGE_TENANT_ROWS_PER_ROUND: usize = 10_000;
const CATCH_UP_CALLS: usize = 10;
const CATCH_UP_STATEMENT: &str = "bench_catch_up";
/// Rounds over the three index sets, each round timing batches and small writes per set.
const INDEX_COST_ROUNDS: usize = 3;
const INDEX_COST_BATCHES: usize = 3;
const INDEX_COST_WRITES: usize = 30;
const FAN_OUT_CONNECTIONS: usize = 1_000;
const FAN_OUT_CURSORS: usize = 20;
const FAN_OUT_FOLDER: &str = "/fan";
/// How long cursors are collected once every connection is confirmed: about 28 checks.
const FAN_OUT_WINDOW: Duration = Duration::from_secs(7);
/// Less than half the 250 ms check interval: arrivals closer than this are one check's.
const BURST_GAP: Duration = Duration::from_millis(100);
const FEED_WAIT: Duration = Duration::from_secs(120);

/// A burst like `npm ci` extracting packages, in one tenant: each check reads this many new
/// files in `BURST_PACKAGES` packages, a `package.json` in the package folder and the rest in its
/// `lib` folder, all of them held (about 2,700 paths asked: the folders and the files).
const BURST_PACKAGES: usize = 300;
const BURST_LIB_FILES: usize = 6;
const BURST_WARM_UP_CHECKS: usize = 3;
const BURST_MEASURED_CHECKS: usize = 10;
/// A check of a 2,100-file burst, in release on a local Postgres. A stat that compared every
/// path with every chain row took about 1 s for such a burst, past the 1 s statement timeout.
const BURST_BUDGET: Duration = Duration::from_millis(100);
/// Files the burst tenant holds before the burst, as a project with its packages installed.
const BURST_PROJECT_FILES: i64 = 20_000;
/// `$2` files of the burst tenant (`$1`) in 100 folders.
const SEED_PROJECT_SQL: &str = "
    INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content_text, content_hash,
                       size_bytes, created_by, modified_by)
    SELECT $1, '/old/d' || (i % 100) || '/f' || i || '.js', 'file', $1, 'x',
           sha256('x'::bytea), 1, 's', 's'
    FROM generate_series(1, $2) i";
/// One round's files and their `create` rows, written in one transaction: `$1` tenant, `$2`
/// round, `$3` packages, `$4` lib files per package.
const SEED_BURST_SQL: &str = "
    WITH files AS (
        INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content_text, content_hash,
                           size_bytes, created_by, modified_by)
        SELECT $1, f.path, 'file', $1, 'x', sha256('x'::bytea), 1, 's', 's'
        FROM (SELECT '/nm/pkg' || i || '/r' || $2 || '.json' AS path
              FROM generate_series(1, $3) i
              UNION ALL
              SELECT '/nm/pkg' || i || '/lib/r' || $2 || '-' || j || '.js'
              FROM generate_series(1, $3) i CROSS JOIN generate_series(1, $4) j) f
        RETURNING tenant_id, id, path, acl_node_id)
    INSERT INTO changes (tenant_id, operation_id, node_id, op, path, acl_node_id, principal, actor)
    SELECT tenant_id, gen_random_uuid(), id, 'create', path, acl_node_id, 's', 's' FROM files";

const ROWS_READ_METRIC: &str = "mindmount_feed_rows_read_total";
/// The most rows a floor read asks for: as a check asks, one more than its default limit.
#[expect(
    clippy::cast_possible_wrap,
    reason = "the default limit is far below i64::MAX"
)]
const READ_LIMIT: i64 = mindmount_server::config::DEFAULT_CHECK_ROW_LIMIT as i64 + 1;
const STATEMENTS_METRIC: &str = "mindmount_feed_statements_total";

/// Owner-run seeding statements; `$1` is an array of tenants.
const SEED_ROOTS_SQL: &str =
    "INSERT INTO nodes (tenant_id, id, path, kind, acl_node_id, created_by, modified_by)
     SELECT u, u, '/', 'dir', u, 's', 's'
     FROM (SELECT gen_random_uuid() AS u FROM generate_series(1, $1)) g
     RETURNING tenant_id";
const SEED_WRITER_FILES_SQL: &str =
    "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content_text,
                        content_hash, size_bytes, created_by, modified_by)
     SELECT t, '/w/f' || i || '.md', 'file', t, 'x', sha256(int8send(i)), 1, 's', 's'
     FROM unnest($1::uuid[]) t CROSS JOIN generate_series(1, $2) i
     RETURNING tenant_id, id, path";
const SEED_READERS_SQL: &str =
    "INSERT INTO acl_entries (tenant_id, acl_node_id, principal_type, principal_id,
                              can_read, can_write, granted_by)
     SELECT t, t, 'user', 'reader-' || t, true, false, 's' FROM unnest($1::uuid[]) t";
const SEED_HISTORY_SQL: &str =
    "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, acl_node_id, principal, actor)
     SELECT t, gen_random_uuid(), t, 'write', '/', t, 's', 's' FROM unnest($1::uuid[]) t";
/// One transaction of change rows: (tenant, node, path); the carrier is the tenant's root.
const INSERT_CHANGES_SQL: &str =
    "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, acl_node_id, principal, actor)
     SELECT t, gen_random_uuid(), n, 'write', p, t, 'bench', 'bench'
     FROM unnest($1::uuid[], $2::uuid[], $3::text[]) AS r(t, n, p)";
const SEED_LARGE_TENANT_SQL: &str =
    "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, acl_node_id, principal, actor)
     SELECT $1, gen_random_uuid(), $1, 'write', '/big/' || i, $1, 's', 's'
     FROM generate_series(1, $2) i";

/// A change row to write: tenant, node, path.
type ChangeRow = (uuid::Uuid, uuid::Uuid, String);

async fn insert_changes(owner: &sqlx::PgPool, rows: &[ChangeRow]) {
    let tenants: Vec<uuid::Uuid> = rows.iter().map(|row| row.0).collect();
    let nodes: Vec<uuid::Uuid> = rows.iter().map(|row| row.1).collect();
    let paths: Vec<&str> = rows.iter().map(|row| row.2.as_str()).collect();
    sqlx::query(INSERT_CHANGES_SQL)
        .bind(&tenants)
        .bind(&nodes)
        .bind(&paths)
        .execute(owner)
        .await
        .unwrap();
}

/// The caller of a seeded tenant: a reader of its root, so each tenant is its own group and
/// the check reads its readable carriers, as for an ordinary token.
fn feed_reader(tenant: uuid::Uuid) -> mindmount_server::auth::Caller {
    mindmount_server::auth::Caller {
        principal: format!("reader-{tenant}"),
        groups: Vec::new(),
        scopes: mindmount_server::auth::Scopes::parse("fs:read fs:write"),
        paths: None,
    }
}

/// One connection per tenant, each subscribing `WATCHED_FOLDER`.
fn hub_of(tenants: &[uuid::Uuid]) -> mindmount_server::feed::hub::Hub {
    use mindmount_server::feed::hub::{ConnectionId, Hub};
    let mut hub = Hub::new();
    for (n, tenant) in (1_u64..).zip(tenants) {
        let conn = ConnectionId(n);
        hub.register(
            conn,
            mindmount_server::store::ids::TenantId::new(*tenant),
            feed_reader(*tenant),
        );
        hub.subscribe(conn, &[p(WATCHED_FOLDER)]);
    }
    hub
}

/// The sum of a counter's samples in the process's metrics.
async fn metric_total(name: &str) -> f64 {
    mindmount_server::telemetry::render_metrics()
        .await
        .lines()
        .filter(|line| {
            line.strip_prefix(name)
                .is_some_and(|rest| rest.starts_with([' ', '{']))
        })
        .filter_map(|line| line.rsplit(' ').next()?.parse::<f64>().ok())
        .sum()
}

/// A check's snapshot, taken as the check takes it.
async fn check_snapshot(app: &TestApp) -> mindmount_server::feed::rows::FeedSnapshot {
    let (tx, snapshot) = mindmount_server::feed::rows::open_check(
        app.state.db.pool(),
        app.state.config.feed.check_statement_timeout,
    )
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    snapshot
}

/// Every pooled connection runs the check's read once, so each has its generic plan.
async fn warm_feed_connections(app: &TestApp) {
    let connections = app.state.config.limits.database.db_max_connections as usize;
    let mut opened = join_all((0..connections).map(|_| app.state.db.pool().acquire())).await;
    for conn in &mut opened {
        let conn = conn.as_mut().unwrap();
        sqlx::query("SELECT count(*) FROM mindmount_feed_rows(pg_current_snapshot(), $1)")
            .bind(READ_LIMIT)
            .execute(&mut **conn)
            .await
            .unwrap();
    }
}

/// What a measured case does between two checks.
enum BetweenChecks<'a> {
    Nothing,
    /// `ROWS_PER_CHECK` rows spread over these tenants' files, `(tenant, node, path)` each.
    WriteFiles(&'a [Vec<ChangeRow>]),
    /// `ROWS_PER_CHECK` rows spread over these tenants, none subscribed.
    WriteUnsubscribed(&'a [uuid::Uuid]),
}

impl BetweenChecks<'_> {
    fn rows(&self, round: usize) -> Vec<ChangeRow> {
        match self {
            Self::Nothing => Vec::new(),
            Self::WriteFiles(files) => (0..ROWS_PER_CHECK)
                .map(|i| {
                    let tenant_files = &files[i % files.len()];
                    let file = (round * 3 + i / files.len()) % tenant_files.len();
                    tenant_files[file].clone()
                })
                .collect(),
            Self::WriteUnsubscribed(tenants) => (0..ROWS_PER_CHECK)
                .map(|i| {
                    let path = format!("/x/r{round}-{i}.md");
                    (tenants[i % tenants.len()], uuid::Uuid::new_v4(), path)
                })
                .collect(),
        }
    }
}

struct FeedGate {
    name: String,
    median: Duration,
    p99: Duration,
    budget: Duration,
    rows_per_check: f64,
    statements_per_check: f64,
    /// A condition besides the budget, such as nothing rescanned.
    also: Option<(String, bool)>,
}

impl FeedGate {
    fn passed(&self) -> bool {
        self.median <= self.budget && self.also.as_ref().is_none_or(|(_, ok)| *ok)
    }
}

/// `MEASURED_CHECKS` checks of `hub` after `WARM_UP_CHECKS` untimed ones, `between` before
/// each; returns the samples, rows read per check and statements per check. The counts are the
/// process's metrics before and after the measured checks: nothing else checks meanwhile (the
/// instance's own check task has no subscription until the fan-out, which runs last).
async fn measure_checks(
    app: &TestApp,
    hub: &mut mindmount_server::feed::hub::Hub,
    between: &BetweenChecks<'_>,
) -> (Vec<Duration>, f64, f64) {
    let owner = app.owner_pool().await;
    let mut since = check_snapshot(app).await;
    let mut samples = Vec::with_capacity(MEASURED_CHECKS);
    let mut rows_before = 0.0;
    let mut statements_before = 0.0;
    for round in 0..WARM_UP_CHECKS + MEASURED_CHECKS {
        if round == WARM_UP_CHECKS {
            rows_before = metric_total(ROWS_READ_METRIC).await;
            statements_before = metric_total(STATEMENTS_METRIC).await;
        }
        let rows = between.rows(round);
        if !rows.is_empty() {
            insert_changes(owner, &rows).await;
        }
        let started = Instant::now();
        let outcome = mindmount_server::feed::check::run_once(&app.state, hub, &since, Vec::new())
            .await
            .unwrap();
        let took = started.elapsed();
        since = outcome.snapshot;
        if round >= WARM_UP_CHECKS {
            samples.push(took);
        }
    }
    let checks = MEASURED_CHECKS as f64;
    let rows = (metric_total(ROWS_READ_METRIC).await - rows_before) / checks;
    let statements = (metric_total(STATEMENTS_METRIC).await - statements_before) / checks;
    (samples, rows, statements)
}

fn feed_gate(
    name: String,
    mut samples: Vec<Duration>,
    budget: Duration,
    rows_per_check: f64,
    statements_per_check: f64,
) -> FeedGate {
    FeedGate {
        name,
        median: percentile(&mut samples, 0.5),
        p99: percentile(&mut samples, 0.99),
        budget,
        rows_per_check,
        statements_per_check,
        also: None,
    }
}

/// The seeded tenants: roots for all, files and a reader grant for the writers (the first
/// `WRITER_TENANTS`), and `HISTORY_ROUNDS` committed changes each. Returns the tenants and
/// each writer's files as change rows.
async fn seed_feed_tenants(app: &TestApp) -> (Vec<uuid::Uuid>, Vec<Vec<ChangeRow>>) {
    let owner = app.owner_pool().await;
    let tenants: Vec<uuid::Uuid> = sqlx::query_scalar(SEED_ROOTS_SQL)
        .bind(i64::try_from(FEED_TENANTS).unwrap())
        .fetch_all(owner)
        .await
        .unwrap();
    let writers = &tenants[..WRITER_TENANTS];
    let files: Vec<(uuid::Uuid, uuid::Uuid, String)> = sqlx::query_as(SEED_WRITER_FILES_SQL)
        .bind(writers)
        .bind(i64::try_from(FILES_PER_WRITER).unwrap())
        .fetch_all(owner)
        .await
        .unwrap();
    let writer_files = writers
        .iter()
        .map(|writer| {
            files
                .iter()
                .filter(|file| file.0 == *writer)
                .cloned()
                .collect()
        })
        .collect();
    sqlx::query(SEED_READERS_SQL)
        .bind(&tenants)
        .execute(owner)
        .await
        .unwrap();
    for _ in 0..HISTORY_ROUNDS {
        sqlx::query(SEED_HISTORY_SQL)
            .bind(&tenants)
            .execute(owner)
            .await
            .unwrap();
    }
    app.owner_raw("ANALYZE nodes; ANALYZE changes; ANALYZE acl_entries;")
        .await;
    (tenants, writer_files)
}

/// What a check's statements cost alone on a warm pooled connection: a `SELECT 1` round trip
/// and the check's read with nothing new, for reading the gates against this machine.
async fn feed_read_floor(app: &TestApp) -> String {
    let mut conn = app.state.db.pool().acquire().await.unwrap();
    let since = check_snapshot(app).await;
    let mut round_trips = Vec::with_capacity(POINT_SAMPLES);
    let mut reads = Vec::with_capacity(POINT_SAMPLES);
    for _ in 0..POINT_SAMPLES {
        let started = Instant::now();
        sqlx::query("SELECT 1").execute(&mut *conn).await.unwrap();
        round_trips.push(started.elapsed());
        let started = Instant::now();
        sqlx::query("SELECT * FROM mindmount_feed_rows($1::pg_snapshot, $2)")
            .bind(since.as_str())
            .bind(READ_LIMIT)
            .execute(&mut *conn)
            .await
            .unwrap();
        reads.push(started.elapsed());
    }
    format!(
        "floor on a warm connection: SELECT 1 p50 {:.2?}, mindmount_feed_rows with nothing new p50 {:.2?} p99 {:.2?}",
        percentile(&mut round_trips, 0.5),
        percentile(&mut reads, 0.5),
        percentile(&mut reads, 0.99)
    )
}

/// The statements other roles than the owner (the app) ran since the last reset, by total time: what a check with
/// changes spends its time on.
async fn print_statement_breakdown(app: &TestApp) {
    let rows: Vec<(String, i64, f64, f64)> = sqlx::query_as(
        "SELECT regexp_replace(left(query, 70), '\\s+', ' ', 'g'), calls,
                mean_exec_time, total_exec_time
         FROM pg_stat_statements
         WHERE userid <> (SELECT oid FROM pg_roles WHERE rolname = current_user)
         ORDER BY total_exec_time DESC LIMIT 8",
    )
    .fetch_all(app.owner_pool().await)
    .await
    .unwrap();
    println!("  statements of the 1,000-changes case, by total time (calls, mean ms in Postgres):");
    for (query, calls, mean, _) in rows {
        println!("    {calls:>7} {mean:>8.3}  {query}");
    }
}

/// The checks of a hub of the first `LONG_TRANSACTION_HUB` tenants while one transaction of an
/// unsubscribed tenant stays open across all of them, `between` before each.
async fn measure_with_transaction_open(
    app: &TestApp,
    tenants: &[uuid::Uuid],
    unsubscribed: &[uuid::Uuid],
    between: &BetweenChecks<'_>,
) -> (Vec<Duration>, f64, f64) {
    // Its own connection: the owner pool is small, and a case may write through it meanwhile.
    let long_pool = sqlx::PgPool::connect(&env().admin_db_url).await.unwrap();
    let mut long = long_pool.begin().await.unwrap();
    sqlx::query(INSERT_CHANGES_SQL)
        .bind(&unsubscribed[..1])
        .bind(vec![uuid::Uuid::new_v4()])
        .bind(vec!["/x/long.md"])
        .execute(&mut *long)
        .await
        .unwrap();
    let mut hub = hub_of(&tenants[..LONG_TRANSACTION_HUB]);
    let measured = measure_checks(app, &mut hub, between).await;
    long.commit().await.unwrap();
    long_pool.close().await;
    measured
}

/// The no-change, held-open (without and with writes) and 1,000-changes gates.
async fn check_cost_gates(
    app: &TestApp,
    tenants: &[uuid::Uuid],
    writer_files: &[Vec<ChangeRow>],
) -> Vec<FeedGate> {
    let mut gates = Vec::new();
    for count in SUBSCRIBED_TENANT_COUNTS {
        let mut hub = hub_of(&tenants[..count]);
        let (samples, rows, statements) =
            measure_checks(app, &mut hub, &BetweenChecks::Nothing).await;
        gates.push(feed_gate(
            format!("no changes, {count} tenants subscribed"),
            samples,
            NO_CHANGE_BUDGET,
            rows,
            statements,
        ));
    }

    let unsubscribed = &tenants[tenants.len() - UNSUBSCRIBED_WRITERS..];
    let (samples, rows, statements) =
        measure_with_transaction_open(app, tenants, unsubscribed, &BetweenChecks::Nothing).await;
    gates.push(feed_gate(
        format!(
            "held open, no writes: one transaction open, nothing else written, \
             {LONG_TRANSACTION_HUB} tenants subscribed"
        ),
        samples,
        HELD_OPEN_BUDGET,
        rows,
        statements,
    ));

    let (samples, rows, statements) = measure_with_transaction_open(
        app,
        tenants,
        unsubscribed,
        &BetweenChecks::WriteUnsubscribed(unsubscribed),
    )
    .await;
    let mut gate = feed_gate(
        format!(
            "held open, with writes: one transaction open, {UNSUBSCRIBED_WRITERS} unsubscribed \
             tenants write {ROWS_PER_CHECK} rows a check, {LONG_TRANSACTION_HUB} tenants subscribed"
        ),
        samples,
        HELD_OPEN_WITH_WRITES_BUDGET,
        rows,
        statements,
    );
    // Each check reads the rows written since the last one, never the open transaction's
    // window again.
    let rescanned = rows > ROWS_PER_CHECK as f64;
    gate.also = Some((
        format!("rows read per check at most {ROWS_PER_CHECK} (nothing rescanned)"),
        !rescanned,
    ));
    gates.push(gate);

    let mut hub = hub_of(tenants);
    sqlx::query("SELECT pg_stat_statements_reset()")
        .execute(app.owner_pool().await)
        .await
        .unwrap();
    let (samples, rows, statements) =
        measure_checks(app, &mut hub, &BetweenChecks::WriteFiles(writer_files)).await;
    print_statement_breakdown(app).await;
    gates.push(feed_gate(
        format!(
            "busy: {ROWS_PER_CHECK} rows a check over {WRITER_TENANTS} groups \
             (1,000 changes a second), {FEED_TENANTS} tenants subscribed"
        ),
        samples,
        CHANGES_BUDGET,
        rows,
        statements,
    ));
    gates
}

/// One burst's files and `create` rows, named after `round`.
async fn seed_burst(owner: &sqlx::PgPool, tenant: uuid::Uuid, round: usize) {
    sqlx::query(SEED_BURST_SQL)
        .bind(tenant)
        .bind(i32::try_from(round).unwrap())
        .bind(i32::try_from(BURST_PACKAGES).unwrap())
        .bind(i32::try_from(BURST_LIB_FILES).unwrap())
        .execute(owner)
        .await
        .unwrap();
}

/// Every pooled connection runs the group call once for `tenant`'s `paths`, so each has made
/// its generic plans for the current statistics.
async fn warm_group_reads(app: &TestApp, tenant: uuid::Uuid, paths: &[FsPath]) {
    use mindmount_server::feed::groups::{GroupAsk, read_groups};
    let caller = feed_reader(tenant);
    let ask = GroupAsk {
        tenant: mindmount_server::store::ids::TenantId::new(tenant),
        caller: &caller,
        paths: paths.to_vec(),
    };
    let connections = app.state.config.limits.database.db_max_connections as usize;
    let mut opened = join_all((0..connections).map(|_| app.state.db.pool().acquire())).await;
    for conn in &mut opened {
        let conn = conn.as_mut().unwrap();
        read_groups(conn, std::slice::from_ref(&ask)).await.unwrap();
    }
}

/// A burst of new files in one tenant, every check: `BURST_MEASURED_CHECKS` checks after
/// `BURST_WARM_UP_CHECKS` untimed ones. A failed check (the statement timeout) fails the gate.
/// The statistics a burst gate runs with.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BurstStatistics {
    /// Taken after the tenant's project was written, every pooled connection's plans made
    /// again for them, and warm-up checks before measuring.
    Fresh,
    /// As production meets a burst: the tenant grew since the last `ANALYZE`, among
    /// thousands of tiny tenants, and the first checks are measured too.
    Stale,
}

async fn burst_gate(app: &TestApp, tenant: uuid::Uuid, statistics: BurstStatistics) -> FeedGate {
    use mindmount_server::feed::hub::{ConnectionId, Hub};
    let owner = app.owner_pool().await;
    let folders: Vec<FsPath> = (1..=BURST_PACKAGES)
        .flat_map(|i| [p(&format!("/nm/pkg{i}")), p(&format!("/nm/pkg{i}/lib"))])
        .collect();
    let mut hub = Hub::new();
    let conn = ConnectionId(1);
    hub.register(
        conn,
        mindmount_server::store::ids::TenantId::new(tenant),
        feed_reader(tenant),
    );
    hub.subscribe(conn, &folders);
    // The tenant's project as it was before the burst. With stale statistics it looks like
    // the tiny tenants of its partition, and a generic plan reads all of its rows for one
    // path: a large group's statements run with custom plans for that (migration 0010).
    sqlx::query(SEED_PROJECT_SQL)
        .bind(tenant)
        .bind(BURST_PROJECT_FILES)
        .execute(owner)
        .await
        .unwrap();
    let warm_up = match statistics {
        BurstStatistics::Fresh => {
            app.owner_raw("ANALYZE nodes;").await;
            warm_group_reads(app, tenant, &folders).await;
            BURST_WARM_UP_CHECKS
        }
        BurstStatistics::Stale => 0,
    };
    let mut since = check_snapshot(app).await;
    let mut samples = Vec::with_capacity(BURST_MEASURED_CHECKS);
    let mut failures = 0;
    let mut rows_before = 0.0;
    let mut statements_before = 0.0;
    for round in 1..=warm_up + BURST_MEASURED_CHECKS {
        if round == warm_up + 1 {
            rows_before = metric_total(ROWS_READ_METRIC).await;
            statements_before = metric_total(STATEMENTS_METRIC).await;
        }
        seed_burst(owner, tenant, round).await;
        let started = Instant::now();
        let outcome =
            mindmount_server::feed::check::run_once(&app.state, &mut hub, &since, Vec::new()).await;
        let took = started.elapsed();
        match outcome {
            // A group whose read failed alone (the statement timeout) fails the gate too.
            Ok(outcome) if outcome.failed_groups.is_empty() => since = outcome.snapshot,
            Ok(outcome) => {
                println!("  burst check {round}: its group failed after {took:.2?}");
                since = outcome.snapshot;
                failures += 1;
            }
            Err(error) => {
                if failures == 0 {
                    println!("  burst check {round} failed after {took:.2?}: {error:?}");
                }
                failures += 1;
            }
        }
        if round > warm_up {
            samples.push(took);
        }
    }
    let checks = BURST_MEASURED_CHECKS as f64;
    let rows = (metric_total(ROWS_READ_METRIC).await - rows_before) / checks;
    let statements = (metric_total(STATEMENTS_METRIC).await - statements_before) / checks;
    let files = BURST_PACKAGES * (1 + BURST_LIB_FILES);
    let mut gate = feed_gate(
        format!(
            "a burst of {files} new files in {BURST_PACKAGES} packages of one tenant a check, \
             {} folders held, {} statistics",
            folders.len(),
            match statistics {
                BurstStatistics::Fresh => "fresh",
                BurstStatistics::Stale => "stale",
            }
        ),
        samples,
        BURST_BUDGET,
        rows,
        statements,
    );
    gate.also = Some((
        format!(
            "no check failed ({failures} of {} failed)",
            warm_up + BURST_MEASURED_CHECKS
        ),
        failures == 0,
    ));
    gate
}

/// Every `changes_*` index a JSON plan reads, and its execution time when it ran.
fn plan_indexes(plan: &serde_json::Value, into: &mut BTreeSet<String>) {
    match plan {
        serde_json::Value::Object(map) => {
            for (key, value) in map {
                match (key.as_str(), value) {
                    ("Index Name", serde_json::Value::String(name))
                        if name.starts_with("changes_") =>
                    {
                        into.insert(name.clone());
                    }
                    _ => plan_indexes(value, into),
                }
            }
        }
        serde_json::Value::Array(items) => items.iter().for_each(|item| plan_indexes(item, into)),
        _ => {}
    }
}

fn describe_plan(plan: &serde_json::Value) -> String {
    let mut indexes = BTreeSet::new();
    plan_indexes(plan, &mut indexes);
    // Partition indexes differ only by partition; one name per kind reads better.
    let kinds: BTreeSet<String> = indexes
        .iter()
        .map(|name| {
            match name
                .split_once('_')
                .and_then(|(_, rest)| rest.split_once('_'))
            {
                Some((_, kind)) => kind.to_owned(),
                None => name.clone(),
            }
        })
        .collect();
    let time = plan[0]["Execution Time"].as_f64().unwrap_or(f64::NAN);
    format!(
        "{} in {time:.2} ms",
        kinds.into_iter().collect::<Vec<_>>().join(", ")
    )
}

/// A catch-up of a tenant that holds most of its partition: which index it reads, custom
/// and generic as executed, and what the real call costs. Reported, not gated: either index
/// gives the same rows.
async fn large_tenant_catch_up(app: &TestApp, tenant: uuid::Uuid) -> Vec<String> {
    use mindmount_server::feed::check::CATCH_UP_ROW_LIMIT;
    use mindmount_server::feed::rows::{CATCH_UP_SQL, CatchUp, open_check, tenant_rows_between};
    use mindmount_server::store::ids::TenantId;

    let owner = app.owner_pool().await;
    let before_all = check_snapshot(app).await;
    for _ in 0..LARGE_TENANT_ROUNDS {
        sqlx::query(SEED_LARGE_TENANT_SQL)
            .bind(tenant)
            .bind(i64::try_from(LARGE_TENANT_ROWS_PER_ROUND).unwrap())
            .execute(owner)
            .await
            .unwrap();
    }
    app.owner_raw("ANALYZE changes;").await;
    let recent = check_snapshot(app).await;
    let rows: Vec<ChangeRow> = (0..ROWS_PER_CHECK)
        .map(|i| (tenant, tenant, format!("/big/new{i}")))
        .collect();
    insert_changes(owner, &rows).await;
    let until = check_snapshot(app).await;
    let (own, partition): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE tenant_id = $1), count(*) FROM changes
         WHERE tableoid = (SELECT tableoid FROM changes WHERE tenant_id = $1 LIMIT 1)",
    )
    .bind(tenant)
    .fetch_one(owner)
    .await
    .unwrap();
    let share = own as f64 / partition as f64 * 100.0;
    let mut lines = vec![format!(
        "large-tenant catch-up: the tenant holds {own} of its partition's {partition} rows ({share:.1}%)"
    )];
    let limit = i64::try_from(CATCH_UP_ROW_LIMIT + 1).unwrap();
    for (label, from) in [
        (format!("{ROWS_PER_CHECK} new rows"), &recent),
        (
            format!(
                "from before {} rows (start_over)",
                LARGE_TENANT_ROUNDS * LARGE_TENANT_ROWS_PER_ROUND
            ),
            &before_all,
        ),
    ] {
        let mut samples = Vec::with_capacity(CATCH_UP_CALLS);
        let mut answer = String::new();
        for _ in 0..CATCH_UP_CALLS {
            let (mut tx, _) = open_check(
                app.state.db.pool(),
                app.state.config.feed.check_statement_timeout,
            )
            .await
            .unwrap();
            let started = Instant::now();
            let read = tenant_rows_between(
                &mut tx,
                TenantId::new(tenant),
                from,
                &until,
                CATCH_UP_ROW_LIMIT,
            )
            .await
            .unwrap();
            samples.push(started.elapsed());
            tx.rollback().await.unwrap();
            answer = match read {
                CatchUp::Rows(rows) => format!("{} rows", rows.len()),
                CatchUp::StartOver => "start_over".to_owned(),
            };
        }

        let (mut tx, _) = open_check(
            app.state.db.pool(),
            app.state.config.feed.check_statement_timeout,
        )
        .await
        .unwrap();
        sqlx::query("SELECT set_config('mindmount.tenant', $1, true)")
            .bind(tenant.to_string())
            .execute(&mut *tx)
            .await
            .unwrap();
        let custom: serde_json::Value = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, FORMAT JSON) {CATCH_UP_SQL}"
        )))
        .bind(tenant)
        .bind(from.as_str())
        .bind(until.as_str())
        .bind(limit)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        // The values are a uuid and two snapshots Postgres printed: no quote inside.
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "SET LOCAL plan_cache_mode = force_generic_plan;
             PREPARE {CATCH_UP_STATEMENT} AS {CATCH_UP_SQL}"
        )))
        .execute(&mut *tx)
        .await
        .unwrap();
        let generic: serde_json::Value = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, FORMAT JSON) EXECUTE {CATCH_UP_STATEMENT}('{tenant}', '{}', '{}', {limit})",
            from.as_str(),
            until.as_str()
        )))
        .fetch_one(&mut *tx)
        .await
        .map(|row| sqlx::Row::get(&row, 0))
        .unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DEALLOCATE {CATCH_UP_STATEMENT}"
        )))
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        lines.push(format!(
            "  {label}: {answer}, call median {:.2?}; custom plan reads {}; generic plan reads {}",
            percentile(&mut samples, 0.5),
            describe_plan(&custom),
            describe_plan(&generic)
        ));
    }
    lines
}

/// Which feed indexes exist while timing writes.
#[derive(Clone, Copy)]
enum FeedIndexes {
    None,
    XidOnly,
    Both,
}

impl FeedIndexes {
    const ALL: [Self; 3] = [Self::None, Self::XidOnly, Self::Both];

    fn label(self) -> &'static str {
        match self {
            Self::None => "no feed index",
            Self::XidOnly => "changes_xid",
            Self::Both => "changes_xid + changes_tenant_xid",
        }
    }

    fn sql(self) -> &'static str {
        match self {
            Self::None => {
                "DROP INDEX IF EXISTS changes_tenant_xid; DROP INDEX IF EXISTS changes_xid;"
            }
            Self::XidOnly => {
                "DROP INDEX IF EXISTS changes_tenant_xid;
                 CREATE INDEX IF NOT EXISTS changes_xid ON changes (xid);"
            }
            Self::Both => {
                "CREATE INDEX IF NOT EXISTS changes_xid ON changes (xid);
                 CREATE INDEX IF NOT EXISTS changes_tenant_xid ON changes (tenant_id, xid);"
            }
        }
    }
}

/// The write cost of the feed's indexes, from the existing write targets (batch 1000 p50,
/// a small inline write p50), with each index set in turn, alternating so that drift spreads
/// over all three. Leaves both indexes in place.
async fn index_cost_line(app: &TestApp) -> String {
    let mut batches: Vec<Vec<Duration>> = vec![Vec::new(); FeedIndexes::ALL.len()];
    let mut writes: Vec<Vec<Duration>> = vec![Vec::new(); FeedIndexes::ALL.len()];
    let batch = |round: usize| {
        app.root()
            .request(Method::POST, "/v1/batch")
            .multipart(batch_form(batch_paths(round, |r, i| {
                format!("/index-cost/r{r}/f{}/doc{i}.md", i % SHALLOW_BATCH_FOLDERS)
            })))
    };
    let mut round = 0;
    for _ in 0..INDEX_COST_ROUNDS {
        for (slot, set) in FeedIndexes::ALL.into_iter().enumerate() {
            sqlx::raw_sql(set.sql())
                .execute(app.owner_pool().await)
                .await
                .unwrap();
            // Untimed: the first batch after the index change plans its statements again.
            round += 1;
            time(app, vec![batch(round).build().unwrap()]).await;
            for _ in 0..INDEX_COST_BATCHES {
                round += 1;
                batches[slot].extend(time(app, vec![batch(round).build().unwrap()]).await);
            }
            let put = |i: usize| {
                app.root()
                    .request(
                        Method::PUT,
                        &Actor::file_url(&format!("/index-cost/w{round}-{i}.md")),
                    )
                    .body(format!("write {i}"))
            };
            writes[slot].extend(time(app, build(INDEX_COST_WRITES, put)).await);
        }
    }
    sqlx::raw_sql(FeedIndexes::Both.sql())
        .execute(app.owner_pool().await)
        .await
        .unwrap();
    let parts: Vec<String> = FeedIndexes::ALL
        .into_iter()
        .enumerate()
        .map(|(slot, set)| {
            format!(
                "{}: batch 1000 p50 {:.1?}, small write p50 {:.2?}",
                set.label(),
                percentile(&mut batches[slot], 0.5),
                percentile(&mut writes[slot], 0.5)
            )
        })
        .collect();
    format!("index cost (write targets): {}", parts.join(" → "))
}

/// Cursor fan-out: `FAN_OUT_CONNECTIONS` real websockets of one tenant subscribe one folder;
/// for `FAN_OUT_CURSORS` cursors, the time from the first connection receiving it to the
/// last. Reported, not gated.
async fn cursor_fan_out(app: &TestApp) -> String {
    use futures::{SinkExt, StreamExt};
    use mindmount_proto::feed::{MountMessage, ServerMessage};
    use mindmount_proto::wire::{TENANT_HEADER, routes};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::http::HeaderValue;

    enum Event {
        Confirmed,
        Cursor(Instant),
    }
    // A subscribe confirms only a folder the caller can see: the folder must exist.
    app.root()
        .seed_text(&format!("{FAN_OUT_FOLDER}/seed.md"), "x")
        .await;
    let address = app.base_url.trim_start_matches("http://").to_owned();
    let url = format!("{}{}", app.base_url.replacen("http", "ws", 1), routes::FEED);
    let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
    let mut readers = Vec::with_capacity(FAN_OUT_CONNECTIONS);
    for _ in 0..FAN_OUT_CONNECTIONS {
        let mut request = url.as_str().into_client_request().unwrap();
        request
            .headers_mut()
            .insert(TENANT_HEADER, HeaderValue::from_str(&app.tenant).unwrap());
        let stream = tokio::net::TcpStream::connect(&address).await.unwrap();
        let (mut socket, _) = tokio_tungstenite::client_async(request, stream)
            .await
            .unwrap();
        let hello = loop {
            let Some(Ok(Message::Text(text))) = socket.next().await else {
                panic!("the feed closed before hello");
            };
            if let ServerMessage::Hello { cursor, .. } =
                serde_json::from_str(text.as_str()).unwrap()
            {
                break cursor;
            }
        };
        let subscribe = MountMessage::Subscribe {
            folders: vec![p(FAN_OUT_FOLDER)],
            cursor: hello,
        };
        socket
            .send(Message::Text(
                serde_json::to_string(&subscribe).unwrap().into(),
            ))
            .await
            .unwrap();
        let events = events.clone();
        readers.push(tokio::spawn(async move {
            while let Some(Ok(message)) = socket.next().await {
                let Message::Text(text) = message else {
                    continue;
                };
                let event = match serde_json::from_str(text.as_str()).unwrap() {
                    ServerMessage::Confirmed { .. } => Event::Confirmed,
                    ServerMessage::Cursor { .. } => Event::Cursor(Instant::now()),
                    _ => continue,
                };
                if events.send(event).is_err() {
                    break;
                }
            }
        }));
    }
    let deadline = tokio::time::Instant::now() + FEED_WAIT;
    async fn next<T>(
        received: &mut tokio::sync::mpsc::UnboundedReceiver<T>,
        deadline: tokio::time::Instant,
    ) -> T {
        tokio::time::timeout_at(deadline, received.recv())
            .await
            .unwrap_or_else(|_| panic!("the fan-out did not finish in {FEED_WAIT:?}"))
            .expect("a reader is running")
    }
    let mut confirmed = 0;
    while confirmed < FAN_OUT_CONNECTIONS {
        if let Event::Confirmed = next(&mut received, deadline).await {
            confirmed += 1;
        }
    }
    // An idle database gives every check the same snapshot, so cursors are told apart by
    // time: a check's deliveries are one burst, and bursts are a check interval apart.
    let mut arrivals: Vec<Instant> = Vec::new();
    let collect_until = Instant::now() + FAN_OUT_WINDOW;
    while Instant::now() < collect_until {
        if let Event::Cursor(at) = next(&mut received, deadline).await {
            arrivals.push(at);
        }
    }
    arrivals.sort();
    let mut bursts: Vec<Vec<Instant>> = Vec::new();
    for at in arrivals {
        match bursts.last_mut() {
            Some(burst) if at.duration_since(*burst.last().unwrap()) < BURST_GAP => burst.push(at),
            _ => bursts.push(vec![at]),
        }
    }
    let seen = bursts.len();
    let mut spreads: Vec<Duration> = bursts
        .iter()
        .filter(|burst| burst.len() == FAN_OUT_CONNECTIONS)
        .map(|burst| burst.last().unwrap().duration_since(burst[0]))
        .collect();
    assert!(
        spreads.len() >= FAN_OUT_CURSORS,
        "{} of {seen} cursor bursts reached every connection",
        spreads.len()
    );
    for reader in readers {
        reader.abort();
    }
    format!(
        "cursor fan-out to {FAN_OUT_CONNECTIONS} connections of one tenant, first to last \
         receipt over {} cursors ({seen} bursts): median {:.2?}, max {:.2?}",
        spreads.len(),
        percentile(&mut spreads, 0.5),
        percentile(&mut spreads, 1.0)
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "benchmark: cargo test --release -p mindmount-server --test bench -- --ignored --nocapture --test-threads=1 feed_check_cost"]
async fn feed_check_cost() {
    mindmount_server::telemetry::metrics_handle();
    let app = TestApp::spawn_open().await;
    let (tenants, writer_files) = seed_feed_tenants(&app).await;
    warm_feed_connections(&app).await;

    // Each part prints as soon as it is measured, so a later failure keeps the earlier numbers.
    println!("{}", feed_read_floor(&app).await);
    let mut gates = check_cost_gates(&app, &tenants, &writer_files).await;
    // Writer tenants: they have a reader grant, and no hub of the other gates is running.
    // Stale first: the fresh case's `ANALYZE` would take the other tenant's statistics too.
    gates.push(burst_gate(&app, tenants[1], BurstStatistics::Stale).await);
    gates.push(burst_gate(&app, tenants[0], BurstStatistics::Fresh).await);
    println!(
        "{:<120} {:>9} {:>9} {:>7} {:>10} {:>11}  gate",
        "feed check", "median", "p99", "budget", "rows/check", "stmts/check"
    );
    for gate in &gates {
        println!(
            "{:<120} {:>9.2?} {:>9.2?} {:>7?} {:>10.1} {:>11.1}  {}",
            gate.name,
            gate.median,
            gate.p99,
            gate.budget,
            gate.rows_per_check,
            gate.statements_per_check,
            if gate.passed() { "PASS" } else { "FAIL" }
        );
        if let Some((condition, ok)) = &gate.also {
            println!("    and {condition}: {}", if *ok { "yes" } else { "no" });
        }
    }
    println!();
    for line in large_tenant_catch_up(&app, tenants[tenants.len() / 2]).await {
        println!("{line}");
    }
    println!("{}", index_cost_line(&app).await);
    // Last: its sockets keep the instance's own check task running, whose feed metrics would
    // count in a gate's numbers.
    println!("{}", cursor_fan_out(&app).await);

    let failed: Vec<&str> = gates
        .iter()
        .filter(|gate| !gate.passed())
        .map(|gate| gate.name.as_str())
        .collect();
    assert!(
        failed.is_empty(),
        "feed gates failed: {}",
        failed.join("; ")
    );
}
