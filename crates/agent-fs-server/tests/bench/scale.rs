//! Scale benchmarks for the benchmark report: folder move and delete from 100k to 800k
//! entries, deleting 1,000 files, and small changes to a 100 MB file. They lift
//! `max_subtree_nodes` so the larger folders can be measured at all.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use agent_fs_proto::api::{DeleteFolderRequest, MoveRequest, WriteBatchItem, WriteBatchRequest};
use futures::StreamExt;
use futures::stream;
use reqwest::Method;

use crate::common::{Actor, TestApp, assert_references_intact, env, p};

const SCALE_SIZES: [i64; 4] = [100_000, 200_000, 400_000, 800_000];
/// Above the largest size, so no folder here is refused.
const SCALE_MAX_NODES: usize = 1_000_000;
const SIDE_REQUEST_DELAY: Duration = Duration::from_millis(200);
const RSS_POLL_INTERVAL: Duration = Duration::from_millis(10);
const DELETE_FILES: usize = 1_000;
const DELETE_CONCURRENCY: usize = 16;
const LARGE_FILE_BYTES: usize = 100 * 1024 * 1024;
const RANGE_BYTES: usize = 4096;
const FIXTURE_UPLOAD_CONCURRENCY: usize = 8;
const FIXTURE_ROOT: &str = "/fixture";
const BYTES_PER_MB: f64 = 1_000_000.0;

/// `files` inline files of 256 bytes under `root`, laid out like a dependency folder:
/// 1,000 files per top folder, 20 per leaf folder. Each file gets its current version row.
fn seed_tree_sql(root: &str, files: i64) -> String {
    format!(
        "WITH file AS (
         INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content, content_sha256,
                            size_bytes, current_version_id, created_by, modified_by)
         SELECT $1, '{root}/p' || (i / 1000) || '/m' || (i / 20) || '/f' || i || '.js', 'file',
                (SELECT r.id FROM nodes r WHERE r.tenant_id = $1 AND r.path = '/'),
                repeat(md5(i::text), 8), sha256(int8send(i)), 256, gen_random_uuid(), 's', 's'
         FROM generate_series(1, {files}) i
         RETURNING tenant_id, id, acl_node_id, current_version_id, content_sha256, size_bytes)
         INSERT INTO versions (tenant_id, id, node_id, change_id, acl_node_id, content_sha256,
                               size_bytes)
         SELECT tenant_id, current_version_id, id, nextval('changes_id_seq'), acl_node_id,
                content_sha256, size_bytes
         FROM file"
    )
}

async fn wal_lsn() -> String {
    let pool = sqlx::PgPool::connect(&env().admin_db_url).await.unwrap();
    let lsn: String = sqlx::query_scalar("SELECT pg_current_wal_lsn()::text")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    lsn
}

/// Versions with an object and their total size: every stored version of a large file is a
/// whole object.
async fn blob_totals() -> (i64, i64) {
    let pool = sqlx::PgPool::connect(&env().admin_db_url).await.unwrap();
    let totals: (i64, i64) = sqlx::query_as(
        "SELECT count(*), coalesce(sum(size_bytes), 0)::bigint FROM versions
             WHERE object_key IS NOT NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    pool.close().await;
    totals
}

async fn wal_bytes_since(start: &str) -> i64 {
    let pool = sqlx::PgPool::connect(&env().admin_db_url).await.unwrap();
    let bytes: i64 =
        sqlx::query_scalar("SELECT pg_wal_lsn_diff(pg_current_wal_lsn(), $1::pg_lsn)::bigint")
            .bind(start)
            .fetch_one(&pool)
            .await
            .unwrap();
    pool.close().await;
    bytes
}

/// Bytes on disk of a partitioned table with its indexes and TOAST.
async fn table_bytes(table: &'static str) -> i64 {
    let pool = sqlx::PgPool::connect(&env().admin_db_url).await.unwrap();
    let bytes: i64 = sqlx::query_scalar(
        "SELECT coalesce(sum(pg_total_relation_size(inhrelid)), 0)::bigint
         FROM pg_inherits WHERE inhparent = $1::regclass",
    )
    .bind(table)
    .fetch_one(&pool)
    .await
    .unwrap();
    pool.close().await;
    bytes
}

/// This process's resident memory in KiB. The server runs in this process.
fn rss_kib() -> i64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|rest| rest.trim().trim_end_matches("kB").trim().parse().ok())
        .unwrap_or(0)
}

/// Runs `work` while sampling this process's RSS; returns the output and the peak growth
/// over the RSS at the start, in MiB.
async fn with_rss_peak<T>(work: impl Future<Output = T>) -> (T, i64) {
    let start = rss_kib();
    let done = Arc::new(AtomicBool::new(false));
    let sampler = tokio::spawn({
        let done = done.clone();
        async move {
            let mut peak = start;
            while !done.load(Ordering::Relaxed) {
                peak = peak.max(rss_kib());
                tokio::time::sleep(RSS_POLL_INTERVAL).await;
            }
            peak
        }
    });
    let output = work.await;
    done.store(true, Ordering::Relaxed);
    let peak = sampler.await.unwrap();
    (output, (peak - start) / 1024)
}

async fn send_ok(request: reqwest::RequestBuilder) -> reqwest::Response {
    let response = request.send().await.expect("request failed");
    let status = response.status();
    assert!(
        status.is_success(),
        "{status}: {}",
        response.text().await.unwrap_or_default()
    );
    response
}

async fn timed(request: reqwest::RequestBuilder) -> Duration {
    let started = Instant::now();
    send_ok(request).await.bytes().await.unwrap();
    started.elapsed()
}

fn mib(bytes: i64) -> f64 {
    #[expect(clippy::cast_precision_loss, reason = "a report figure")]
    let value = bytes as f64 / (1024.0 * 1024.0);
    value
}

/// Prints the plan and trigger times of deleting one 1,000-file top folder of `root`,
/// in a transaction that is rolled back.
async fn explain_folder_delete(app: &TestApp, root: &str) {
    let tenant = app.tenant_id().await;
    let pool = sqlx::PgPool::connect(&env().admin_db_url).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    let lower = format!("{root}/p1/");
    let upper = format!("{root}/p10");
    let plan: Vec<String> = sqlx::query_scalar(
        "EXPLAIN (ANALYZE, TIMING OFF) DELETE FROM nodes
         WHERE tenant_id = $1 AND path > $2 AND path < $3",
    )
    .bind(tenant)
    .bind(lower)
    .bind(upper)
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    pool.close().await;
    println!("plan of a 1,000-file folder delete (rolled back):");
    for line in plan {
        println!("    {line}");
    }
}

/// `BENCH_NO_CARRIER_INDEX=1` drops the index migration 0005 adds, to measure the state
/// before it.
fn without_carrier_index() -> bool {
    std::env::var("BENCH_NO_CARRIER_INDEX").is_ok_and(|value| value == "1")
}

/// Single-file deletes timed in each large folder before it moves.
const SINGLE_DELETES: usize = 20;

/// One size: seed, time single-file deletes, move the folder while timing a write next to
/// it and a read inside it, then delete the moved folder. Prints as it goes, so a slow
/// delete does not hide the move.
async fn tree_run(app: &TestApp, files: i64) {
    let root = format!("/big{files}");
    let moved = format!("/moved{files}");
    app.owner_sql(&seed_tree_sql(&root, files)).await;
    app.owner_raw("ANALYZE nodes; CHECKPOINT;").await;
    let table_before = table_bytes("nodes").await;
    let mut single_deletes = Vec::with_capacity(SINGLE_DELETES);
    for i in 1..=SINGLE_DELETES {
        let path = format!("{root}/p0/m{}/f{i}.js", i / 20);
        single_deletes
            .push(timed(app.root().request(Method::DELETE, &Actor::file_url(&path))).await);
    }
    single_deletes.sort();
    let single_delete_p50 = single_deletes[SINGLE_DELETES / 2];
    if without_carrier_index() {
        println!(
            "{files:>8} files in the folder: single DELETE p50 {single_delete_p50:>9.2?} (no carrier index)"
        );
        return;
    }
    if files == SCALE_SIZES[0] {
        explain_folder_delete(app, &root).await;
    }

    let move_request = app
        .root()
        .request(Method::POST, "/v1/move")
        .json(&MoveRequest {
            from: p(&root),
            to: p(&moved),
            overwrite: false,
            target_if_match: None,
        });
    let side_write = app
        .root()
        .request(
            Method::PUT,
            &Actor::file_url(&format!("/side{files}/note.md")),
        )
        .body("written while a folder moves");
    let inside_read = app
        .root()
        .request(Method::GET, "/v1/stat")
        .query(&[("path", format!("{root}/p1/m50/f1000.js"))]);
    let wal_start = wal_lsn().await;
    let ((move_time, side_write, side_read_inside), move_rss) = with_rss_peak(async {
        let move_task = timed(move_request);
        let side = async {
            tokio::time::sleep(SIDE_REQUEST_DELAY).await;
            (timed(side_write).await, timed_any(inside_read).await)
        };
        let (move_time, (write, read)) = tokio::join!(move_task, side);
        (move_time, write, read)
    })
    .await;
    let move_wal = wal_bytes_since(&wal_start).await;
    println!(
        "{files:>8} nodes {:>6.0}MB | single DELETE p50 {single_delete_p50:>9.2?} | move {move_time:>10.2?} WAL {:>6.0}MB RSS +{move_rss}MB | during move: side write {side_write:>9.2?}, read inside {side_read_inside:>9.2?}",
        mib(table_before),
        mib(move_wal),
    );

    if std::env::var("BENCH_MOVE_ONLY").is_ok_and(|value| value == "1") {
        return;
    }
    let wal_start = wal_lsn().await;
    let delete_request = app
        .root()
        .request(Method::POST, "/v1/delete-folder")
        .json(&DeleteFolderRequest { path: p(&moved) });
    let (delete_time, delete_rss) = with_rss_peak(timed(delete_request)).await;
    let delete_wal = wal_bytes_since(&wal_start).await;
    println!(
        "{files:>8} delete-folder {delete_time:>10.2?} WAL {:>6.0}MB RSS +{delete_rss}MB",
        mib(delete_wal),
    );
}

/// Times a request whatever its status (a read inside a moving folder may find it gone).
async fn timed_any(request: reqwest::RequestBuilder) -> Duration {
    let started = Instant::now();
    let response = request.send().await.expect("request failed");
    response.bytes().await.unwrap();
    started.elapsed()
}

#[tokio::test]
#[ignore = "benchmark: cargo test --release -p agent-fs-server --test bench folder_scale -- --ignored --nocapture"]
async fn folder_scale() {
    crate::print_postgres_profile().await;
    let app = TestApp::spawn_with(|config| {
        config.limits.listing.max_subtree_nodes = SCALE_MAX_NODES;
    })
    .await;
    if without_carrier_index() {
        app.owner_raw("DROP INDEX nodes_carrier;").await;
        println!("(nodes_carrier index dropped: the state before migration 0005)");
    }
    for files in SCALE_SIZES {
        tree_run(&app, files).await;
    }
    println!(
        "changes table after all runs: {:.0}MB",
        mib(table_bytes("changes").await)
    );
}

fn delete_path(round: &str, i: usize) -> String {
    format!("/del/{round}/f{}/doc{i}.md", i % 50)
}

async fn seed_delete_round(app: &TestApp, round: &str) {
    let items = (0..DELETE_FILES)
        .map(|i| WriteBatchItem {
            path: p(&delete_path(round, i)),
            content: format!("doc {i}"),
            media_type: None,
            external_key: None,
            metadata: None,
            if_version: None,
        })
        .collect();
    send_ok(
        app.root()
            .request(Method::POST, "/v1/write-batch")
            .json(&WriteBatchRequest { items }),
    )
    .await;
}

fn delete_requests<'a>(
    app: &'a TestApp,
    round: &'a str,
) -> impl Iterator<Item = reqwest::RequestBuilder> + 'a {
    (0..DELETE_FILES).map(move |i| {
        app.root()
            .request(Method::DELETE, &Actor::file_url(&delete_path(round, i)))
    })
}

#[tokio::test]
#[ignore = "benchmark: cargo test --release -p agent-fs-server --test bench delete_many -- --ignored --nocapture"]
async fn delete_many() {
    crate::print_postgres_profile().await;
    let app = TestApp::spawn().await;
    if without_carrier_index() {
        app.owner_raw("DROP INDEX nodes_carrier;").await;
        println!("(nodes_carrier index dropped: the state before migration 0005)");
    }
    // Warm the pool and the statements.
    seed_delete_round(&app, "warm").await;
    let started = Instant::now();
    for request in delete_requests(&app, "warm") {
        send_ok(request).await;
    }
    let warm = started.elapsed();

    seed_delete_round(&app, "sequential").await;
    let started = Instant::now();
    for request in delete_requests(&app, "sequential") {
        send_ok(request).await;
    }
    let sequential = started.elapsed();

    seed_delete_round(&app, "concurrent").await;
    let started = Instant::now();
    stream::iter(delete_requests(&app, "concurrent"))
        .for_each_concurrent(DELETE_CONCURRENCY, |request| async {
            send_ok(request).await;
        })
        .await;
    let concurrent = started.elapsed();

    seed_delete_round(&app, "folder").await;
    let folder = timed(app.root().request(Method::POST, "/v1/delete-folder").json(
        &DeleteFolderRequest {
            path: p("/del/folder"),
        },
    ))
    .await;

    seed_delete_round(&app, "writebatch").await;
    // Seeding time of a 1,000-item write-batch, for comparison.
    let items = (0..DELETE_FILES)
        .map(|i| WriteBatchItem {
            path: p(&format!("/wb/f{}/doc{i}.md", i % 50)),
            content: format!("doc {i}"),
            media_type: None,
            external_key: None,
            metadata: None,
            if_version: None,
        })
        .collect();
    let write_batch = timed(
        app.root()
            .request(Method::POST, "/v1/write-batch")
            .json(&WriteBatchRequest { items }),
    )
    .await;

    println!("{:<44} {:>10}", "delete 1,000 files", "time");
    println!(
        "{:<44} {:>10.2?}",
        "one DELETE each, one after another (cold)", warm
    );
    println!(
        "{:<44} {:>10.2?}",
        "one DELETE each, one after another", sequential
    );
    println!(
        "{:<44} {:>10.2?}",
        format!("one DELETE each, {DELETE_CONCURRENCY} at a time"),
        concurrent
    );
    println!(
        "{:<44} {:>10.2?}",
        "delete-folder of the 1,000 files", folder
    );
    println!(
        "{:<44} {:>10.2?}",
        "write-batch of 1,000 files (comparison)", write_batch
    );
}

fn large_content(changed_byte: Option<usize>) -> Vec<u8> {
    let mut content: Vec<u8> = (0..LARGE_FILE_BYTES)
        .map(|i| {
            #[expect(clippy::cast_possible_truncation, reason = "a byte pattern")]
            let byte = (i.wrapping_mul(2_654_435_761) >> 13) as u8;
            byte
        })
        .collect();
    if let Some(at) = changed_byte {
        content[at] ^= 0xff;
    }
    content
}

fn etag_of(response: &reqwest::Response) -> String {
    response
        .headers()
        .get(reqwest::header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
#[ignore = "benchmark: cargo test --release -p agent-fs-server --test bench large_file -- --ignored --nocapture"]
async fn large_file() {
    crate::print_postgres_profile().await;
    let app = TestApp::spawn().await;
    let url = Actor::file_url("/large/data.bin");
    let original = large_content(None);
    let changed = large_content(Some(LARGE_FILE_BYTES / 2));

    // Warm-up with a different path, so the timed PUT is a create on a warm server.
    send_ok(
        app.root()
            .request(Method::PUT, &Actor::file_url("/large/warm.bin"))
            .body(original.clone()),
    )
    .await;

    let started = Instant::now();
    let response = send_ok(app.root().request(Method::PUT, &url).body(original.clone())).await;
    let etag = etag_of(&response);
    response.bytes().await.unwrap();
    let create = started.elapsed();

    let started = Instant::now();
    let response = send_ok(
        app.root()
            .request(Method::PUT, &url)
            .header(reqwest::header::IF_MATCH, &etag)
            .body(changed),
    )
    .await;
    let etag = etag_of(&response);
    response.bytes().await.unwrap();
    let one_byte = started.elapsed();

    let started = Instant::now();
    let response = send_ok(
        app.root()
            .request(Method::POST, &format!("{url}?append"))
            .header(reqwest::header::IF_MATCH, &etag)
            .body(vec![b'x']),
    )
    .await;
    response.bytes().await.unwrap();
    let append = started.elapsed();

    let whole_read = timed(app.root().request(Method::GET, &url)).await;
    let range_read = timed(app.root().request(Method::GET, &url).header(
        reqwest::header::RANGE,
        format!("bytes=0-{}", RANGE_BYTES - 1),
    ))
    .await;

    println!("{:<44} {:>10}", "100 MB file", "time");
    println!("{:<44} {:>10.2?}", "create (PUT 100 MB)", create);
    println!(
        "{:<44} {:>10.2?}",
        "change 1 byte (PUT 100 MB with If-Match)", one_byte
    );
    println!("{:<44} {:>10.2?}", "append 1 byte", append);
    println!("{:<44} {:>10.2?}", "read whole", whole_read);
    println!("{:<44} {:>10.2?}", "read 4 KB range", range_read);
    let (blobs, blob_bytes) = blob_totals().await;
    println!(
        "stored blobs: {blobs}, {:.0}MB in total (each version is a whole object)",
        mib(blob_bytes)
    );
}

/// Every regular file under `dir` (symlinks skipped) with its size, as a path relative to
/// the fixture root.
fn walk_fixture(root: &std::path::Path, dir: &std::path::Path, files: &mut Vec<(String, u64)>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            walk_fixture(root, &entry.path(), files);
        } else if kind.is_file() {
            let relative = entry.path().strip_prefix(root).unwrap().to_path_buf();
            let relative = relative.to_string_lossy().replace('\\', "/");
            files.push((relative, entry.metadata().unwrap().len()));
        }
    }
}

fn megabytes(bytes: i64) -> f64 {
    #[expect(clippy::cast_precision_loss, reason = "a report figure")]
    let value = bytes as f64 / BYTES_PER_MB;
    value
}

/// Stored bytes of a tree of real files at the default inline threshold: uploads each file
/// once and splits the stored bytes into inline text and S3 objects (`B`, the bytes a
/// version-keeping policy multiplies). Sizes are in MB of 1,000,000 bytes.
#[tokio::test]
#[ignore = "benchmark: BENCH_FIXTURE_DIR=<dir> cargo test --release -p agent-fs-server --test bench fixture_storage -- --ignored --nocapture"]
async fn fixture_storage() {
    let Ok(dir) = std::env::var("BENCH_FIXTURE_DIR") else {
        println!("BENCH_FIXTURE_DIR is not set: skipping");
        return;
    };
    let root = std::path::PathBuf::from(&dir);
    let mut files = Vec::new();
    walk_fixture(&root, &root, &mut files);
    let on_disk: u64 = files.iter().map(|(_, size)| size).sum();

    let app = TestApp::spawn().await;
    let refused: Vec<String> = stream::iter(files.iter())
        .map(|(relative, _)| {
            let app = &app;
            let root = &root;
            async move {
                let url_path = format!("{FIXTURE_ROOT}/{relative}");
                let Ok(fs_path) = agent_fs_proto::path::FsPath::parse(&url_path) else {
                    return Some(format!("{relative}: not a valid path"));
                };
                let body = std::fs::read(root.join(relative)).unwrap();
                let response = app
                    .root()
                    .request(Method::PUT, &format!("/v1/files/{}", fs_path.to_url_tail()))
                    .body(body)
                    .send()
                    .await
                    .expect("request failed");
                let status = response.status();
                (!status.is_success()).then(|| format!("{relative}: {status}"))
            }
        })
        .buffer_unordered(FIXTURE_UPLOAD_CONCURRENCY)
        .filter_map(|refusal| async move { refusal })
        .collect()
        .await;
    for refusal in &refused {
        println!("refused {refusal}");
    }

    let inline = app
        .owner_texts(
            "SELECT count(*) || ' ' || coalesce(sum(size_bytes), 0) FROM nodes
             WHERE tenant_id = $1 AND kind = 'file' AND content IS NOT NULL",
        )
        .await;
    let objects = app
        .owner_texts(
            "SELECT count(*) || ' ' || coalesce(sum(size_bytes), 0) FROM versions
             WHERE tenant_id = $1 AND object_key IS NOT NULL",
        )
        .await;
    let split = |row: &[String]| -> (i64, i64) {
        let (count, bytes) = row[0].split_once(' ').unwrap();
        (count.parse().unwrap(), bytes.parse().unwrap())
    };
    let (inline_files, inline_bytes) = split(&inline);
    let (object_files, object_bytes) = split(&objects);
    println!(
        "fixture {dir}: files {} ({:.1} MB on disk), refused {}, inline {inline_files} ({:.1} MB), objects {object_files} (B = {:.1} MB)",
        files.len(),
        megabytes(i64::try_from(on_disk).unwrap()),
        refused.len(),
        megabytes(inline_bytes),
        megabytes(object_bytes),
    );
    assert_references_intact(&app).await;
}
