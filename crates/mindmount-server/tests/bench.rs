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
                            content_sha256, size_bytes, created_by, modified_by)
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
#[ignore = "benchmark: cargo test --release -p mindmount-server --test bench -- --ignored --nocapture"]
async fn server_side_targets() {
    let app = TestApp::spawn().await;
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
