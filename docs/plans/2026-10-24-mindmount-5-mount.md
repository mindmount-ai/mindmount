# mindmount Mount, Plan 2 of 2 (Plan 5): the Mount — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `mindmount mount`: a Linux FUSE mount of one mindmount subtree that behaves like a
local folder for common tools, stays smooth (1 s freshness, ETag-validated page cache,
ranged reads), never silently overwrites a change it did not see, and runs as a sidecar.

**Architecture:**
- A new crate `mindmount-mount` holds **`MountCore`**: every behaviour of the mount in plain,
  async Rust (tokio) with no `fuser` types. It owns the inode table, metadata records, the
  disk content cache, write buffers, the base-ETag rule, local empty folders, rejected
  names, the error mapping and the virtual `/.mindmount/` folder. It builds and is tested on
  macOS against a real server.
- A thin Linux-only **adapter** implements `fuser::Filesystem` (fuser 0.18, `&self`
  methods). Each request is moved onto a tokio task that calls `MountCore` and replies from
  that task, so a slow request never blocks another.
- **`mindmount mount`** (CLI, `mount` cargo feature, Linux) wires the client, the core, the
  fuser session, signals and the stale-mount cleanup together.
- Real mounts are exercised only inside Docker (`docker/mount-e2e/`), never on a developer's
  machine.

**Tech Stack:** As Plans 1–4, plus `fuser =0.18.0` (Linux only, pure-Rust mount through
`fusermount3`, no libfuse), `globset`, `tempfile`, `libc`, `toml`; Docker images
`debian:bookworm-slim` + `fuse3`, `ghcr.io/shopify/toxiproxy:2.9.0`, pjdfstest (fleetfs fork,
commit `d3beed6f5f15c204a8af3df2f518241931a42e94`) and fsx (fleetfs `fuse-xfstests`, tag
`fleetfs-xfs-v2026.03.20`).

**Spec:** `docs/specs/2026-10-24-mindmount-mount-design.md` (everything except the
"Server and client changes" section, which Plan 4 builds).

**Prerequisites:** Plan 4 (`docs/plans/2026-10-24-mindmount-4-mount-server-client.md`)
is complete. This plan consumes exactly these client items (binding contract; Plan 4's
"Produces for Plan 5" section is the authority if it records a deviation):

```rust
// mindmount_client (as recorded in Plan 4's "Produces for Plan 5")
pub struct ClientConfig { pub request_timeout: Duration, pub connect_timeout: Duration,
                          pub stall_timeout: Duration, pub min_upload_bytes_per_sec: u64,
                          pub retry: RetryPolicy }
pub struct RetryPolicy { pub attempts: u32, pub delays: Vec<Duration> }
pub enum Auth { Bearer(String), TokenFile(PathBuf), Open { tenant, principal, groups, scope } }
impl Client {
    pub fn with_config(base_url: impl Into<String>, auth: Auth, config: ClientConfig) -> Self;
    pub async fn put_with(&self, path: &FsPath, body: reqwest::Body, opts: &WriteOptions) -> Result<EntryMeta>;
    pub async fn append(&self, path: &FsPath, bytes: Bytes, base_size: u64, if_match: &str, idempotency_key: Uuid) -> Result<EntryMeta>;
    pub async fn delete_with(&self, path: &FsPath, opts: &WriteOptions) -> Result<()>;
    pub async fn move_with(&self, request: &MoveRequest, idempotency_key: Option<Uuid>) -> Result<MoveResponse>;
    pub async fn get_if_changed(&self, path: &FsPath, if_none_match: Option<&str>) -> Result<Fetched>;
    pub async fn read_range(&self, path: &FsPath, range: std::ops::Range<u64>, if_match: &str) -> Result<Bytes>;
    pub async fn read_batch_page(&self, request: &ReadBatchPrefixRequest) -> Result<ReadBatchPage>;
    // existing: stat, list, list_all
}
pub enum WriteCondition { None, IfMatch(String), IfAbsent }
pub struct WriteOptions { pub condition: WriteCondition, pub idempotency_key: Option<Uuid>,
                          pub media_type: Option<String>, pub content_length: Option<u64> }
pub enum Fetched { NotModified, Content { bytes: Bytes, etag: String } }
pub struct ReadBatchPrefixRequest { pub prefix: FsPath, pub cursor: Option<String>, pub inline_max_bytes: u64, pub max_bytes: Option<u64> }
pub struct ReadBatchPage { pub items: Vec<ReadBatchItem>, pub next_cursor: Option<String> }
pub enum ClientError { Api { status, error }, Timeout, Http(reqwest::Error), Decode(..),
                       TokenFile(io::Error), InvalidToken, MissingHeader(&'static str) }
// MoveRequest (mindmount_proto::api) gains `target_if_match: Option<String>` (requires overwrite).
// mindmount_proto::types::parse_etag(&str) -> Option<(Uuid, i64)> recovers node id and version.
```

Retry facts this plan relies on (Plan 4): the client's retry boundary includes reading the
response body (a connection cut after the headers is retried; an exhausted one surfaces as
`ClientError::Http`/`Timeout`, which this plan treats as an unknown outcome — Concurrency
model rule 4); reads retry on connection errors, timeouts and `5xx`; `put_with`/`delete_with` retry only with a key (this plan always sends a
key); `append` always retries; `move_with` retries only with a key; **a streamed `reqwest::Body` is
sent once** — so uploads up to `IN_MEMORY_UPLOAD_MAX_BYTES` (64 MiB) are sent as `Bytes`;
a replay with the same key after a lost response returns the original result; with
`Auth::TokenFile` a `401` re-reads the token and retries once. `read-batch` prefix entries are
files, links (`kind = Link`, `link_target`) and anchors (`kind = Dir`) in path byte order;
implicit folders are *not* entries and are derived from paths.

All client imports in this plan go through one module, `remote.rs` (Task 2). If Plan 4 named
anything differently, only `remote.rs` changes.

## Global Constraints

Plans 1–4's constraints apply unchanged. The ones this plan leans on:

- **Never mount on the developer's machine.** Every real FUSE mount runs inside a Linux
  container (`--device /dev/fuse --cap-add SYS_ADMIN`). Do not install macFUSE or FUSE-T.
- **Rust for Linux-only code is built only inside Docker** (or on Linux CI). On macOS, the
  `adapter`/`runner` modules are `#[cfg(target_os = "linux")]` and are checked with
  `docker/dev/linux-check.sh` (Task 12). Never run `cargo build --target …-linux-…` on macOS.
- **Disk.** The workspace keeps the lean dev profile (`debug = "line-tables-only"`, no debug
  info for dependencies). Docker builds use BuildKit cache mounts; never copy `target/` into
  an image. After e2e runs, `docker compose -p <project> down -v`.
- **Core has no fuser types.** `crates/mindmount-mount/src/core/**` and every module except
  `adapter.rs` and `runner.rs` compile on macOS; `fuser` is a
  `[target.'cfg(target_os = "linux")'.dependencies]` entry.
- **The server is the authority** for permissions, versions and existence. The mount
  caches; it never decides access.
- **Freshness:** kernel attribute/entry TTL 1 s (never 0); negative entries 1 s and only
  after a real `404`; metadata records 1 s; each `opendir` re-lists (or reads a fresh
  subtree snapshot, Task 11).
- **Saves are conditional** on the base ETag (spec "The base ETag"); a failed condition is
  `ESTALE` + an error-log line; no conflict copies.
- **Uploads happen on `flush`/`fsync` only; `release` never commits.**
- **The "Concurrency model" section below binds every task**: per-file `InodeLock`s, lock
  order, read-your-writes, pending upload keys, the owned cache folder, bounded loads.
- **Errno values come from `libc`** through `crate::errno::Errno`; never hard-code numbers.
- **Every task** ends with `cargo fmt --all`, `cargo clippy --all-targets -- -D warnings`
  (macOS or Linux), the task's tests, and a commit whose message ends with
  `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Dependencies are added with
  `cargo add` (latest versions), except `fuser`, which is pinned `=0.18.0`.
- Commands run from `apps/mindmount` unless stated.

## File Structure

```
apps/mindmount/
├── Cargo.toml                                  # workspace members gain the two new crates
├── crates/
│   ├── mindmount-testkit/                       # NEW (Task 1): shared test containers + test server
│   │   ├── Cargo.toml
│   │   └── src/lib.rs                          # env(), TestServer, admin helpers over HTTP
│   ├── mindmount-server/tests/common/mod.rs     # MODIFY (Task 1): env() comes from testkit
│   ├── mindmount-mount/                         # NEW
│   │   ├── Cargo.toml
│   │   ├── src/
│   │   │   ├── lib.rs                          # module tree, public re-exports
│   │   │   ├── config.rs                       # MountConfig + defaults, MountSettings (TOML)  (T1)
│   │   │   ├── names.rs                        # RejectedNames, name checks                     (T1)
│   │   │   ├── errno.rs                        # Errno, Op, errno_for, is_not_found             (T2)
│   │   │   ├── remote.rs                       # Remote: client wrapper, counters, health, limit(T2)
│   │   │   ├── notify.rs                       # KernelNotifier trait, Noop/Recording           (T3)
│   │   │   ├── locks.rs                        # InodeLocks, InodeGuard (Concurrency model)      (T3)
│   │   │   ├── workdir.rs                      # MountDir: owned, locked per-mount folder        (T3)
│   │   │   ├── attr.rs                         # Attr, Kind, Entry, attr_from_meta, link_text    (T3)
│   │   │   ├── inodes.rs                       # InodeTable, Origin                              (T3)
│   │   │   ├── meta.rs                         # MetaCache (records + freshness)                 (T3)
│   │   │   ├── status.rs                       # ErrorLog, status render, virtual inodes         (T3, T10)
│   │   │   ├── content.rs                      # ContentCache (disk LRU)                          (T5)
│   │   │   ├── buffer.rs                       # WriteBuffer, BufferMode, WriteState              (T7)
│   │   │   ├── prefetch.rs                     # RecursiveDetector, SubtreeSnapshot               (T11)
│   │   │   ├── core/
│   │   │   │   ├── mod.rs                      # MountCore, Inner, handles, shared helpers        (T3)
│   │   │   │   ├── lookup.rs                   # lookup, getattr, readlink                        (T3)
│   │   │   │   ├── dir.rs                      # opendir, readdir, releasedir                     (T4, T11)
│   │   │   │   ├── read.rs                     # open (read), read, small + ranged                (T5, T6)
│   │   │   │   ├── write.rs                    # create, open (write), write, flush, fsync,
│   │   │   │   │                               #   release, setattr, commit, append handles       (T7, T8)
│   │   │   │   ├── namespace.rs                # rename, unlink, mkdir, rmdir                     (T9)
│   │   │   │   └── shutdown.rs                 # shutdown flush                                   (T10)
│   │   │   ├── adapter.rs                      # linux: fuser::Filesystem → MountCore             (T12)
│   │   │   └── runner.rs                       # linux: mount(), signals, stale unmount           (T12)
│   │   └── tests/
│   │       ├── common/mod.rs                   # Harness: server + MountCore + helpers            (T3)
│   │       ├── common/proxy.rs                 # breakable TCP proxy                              (T7, T10)
│   │       ├── workdir.rs, lookup.rs, dirs.rs, read_small.rs, read_large.rs, write.rs,
│   │       │   write_memory.rs, append.rs, namespace.rs, failures.rs, prefetch.rs
│   └── mindmount-cli/
│       ├── Cargo.toml                          # `mount` feature                                   (T12)
│       └── src/{main.rs, commands.rs, mount.rs}                                                      (T12)
├── docker/
│   ├── dev/linux-check.sh                      # clippy + tests for Linux-only code in Docker     (T12)
│   ├── mount/Dockerfile, mount/compose.example.yml                                                  (T13)
│   └── mount-e2e/                              # e2e suite + benchmark                            (T14, T15)
│       ├── compose.yml, run.sh, runner.Dockerfile, toxiproxy.json
│       ├── known-pjdfstest-failures.txt
│       └── tests/{conftest.py, test_behaviour.py, test_two_mounts.py,
│                   test_failures.py, test_suites.py, bench.py}
├── README.md                                   # mount + Kubernetes sections                       (T13)
└── ../../.github/workflows/mindmount.yml        # Linux mount job                                   (T15)
```

### Core API (shared vocabulary for every task)

```rust
pub type Ino = u64;
pub const ROOT_INO: Ino = 1;          // the mount root (MountConfig::root on the server)
pub const STATUS_DIR_INO: Ino = 2;    // /.mindmount
pub const ERRORS_FILE_INO: Ino = 3;   // /.mindmount/errors
pub const STATUS_FILE_INO: Ino = 4;   // /.mindmount/status
pub const FIRST_DYNAMIC_INO: Ino = 16;

pub enum Kind { File, Dir, Symlink }
pub struct Attr { pub ino: Ino, pub kind: Kind, pub size: u64, pub mtime: SystemTime,
                  pub perm: u16, pub uid: u32, pub gid: u32 }
pub struct Entry { pub attr: Attr, pub ttl: Duration }
pub enum Lookup { Found(Entry), NotFound { cache_for: Duration } }
pub struct DirItem { pub offset: u64, pub name: String, pub attr: Attr }
pub struct OpenMode { pub read: bool, pub write: bool, pub truncate: bool,
                      pub append: bool, pub exclusive: bool }
pub struct Opened { pub fh: u64, pub keep_cache: bool, pub direct_io: bool }
pub struct SetAttr { pub size: Option<u64> }        // mode/uid/gid/times are accepted, not stored

impl MountCore {   // all async methods return Result<_, Errno>
    pub fn new(config: MountConfig, client: Client, notifier: Arc<dyn KernelNotifier>) -> io::Result<Self>;
    pub async fn lookup(&self, parent: Ino, name: &str) -> Result<Lookup, Errno>;
    pub async fn getattr(&self, ino: Ino) -> Result<Entry, Errno>;
    pub async fn setattr(&self, ino: Ino, fh: Option<u64>, change: SetAttr) -> Result<Entry, Errno>;
    pub async fn readlink(&self, ino: Ino) -> Result<String, Errno>;
    pub async fn opendir(&self, ino: Ino) -> Result<u64, Errno>;
    pub fn readdir(&self, fh: u64, offset: u64) -> Result<Vec<DirItem>, Errno>;
    pub fn releasedir(&self, fh: u64);
    pub async fn open(&self, ino: Ino, mode: OpenMode) -> Result<Opened, Errno>;
    pub async fn create(&self, parent: Ino, name: &str, mode: OpenMode) -> Result<(Entry, Opened), Errno>;
    pub async fn read(&self, fh: u64, offset: u64, size: u32) -> Result<Bytes, Errno>;
    pub async fn write(&self, fh: u64, offset: u64, data: Bytes) -> Result<u32, Errno>;
    pub async fn flush(&self, fh: u64) -> Result<(), Errno>;
    pub async fn fsync(&self, fh: u64) -> Result<(), Errno>;
    pub async fn release(&self, fh: u64);
    pub async fn rename(&self, parent: Ino, name: &str, new_parent: Ino, new_name: &str, no_replace: bool) -> Result<(), Errno>;
    pub async fn unlink(&self, parent: Ino, name: &str) -> Result<(), Errno>;
    pub async fn mkdir(&self, parent: Ino, name: &str) -> Result<Entry, Errno>;
    pub async fn rmdir(&self, parent: Ino, name: &str) -> Result<(), Errno>;
    pub async fn shutdown(&self, deadline: Duration) -> ShutdownReport;
    pub fn request_counts(&self) -> RequestCounts;
}
```

`MountCore` is `Clone` (an `Arc<Inner>`), so background work (read-ahead) can hold a copy.

## Concurrency model

The kernel sends requests for the same file from different processes at the same time,
and every request runs on its own task. These rules bind every task; a reviewer rejects
code that breaks them.

**1. One `InodeLock` per inode.** `InodeLocks` (Task 3, `src/locks.rs`) hands out an async
lock per inode number; `MountCore::lock_inode(ino) -> InodeGuard` and
`MountCore::lock_inodes(&[ino]) -> Vec<InodeGuard>` take them. The `InodeLock` is held for
the whole of:

| Operation | Inodes locked |
|---|---|
| Opening for write: checking for a write state, creating it (including the network calls that load content), counting the handle | the file |
| `release` of a write handle (count down, drop the state, detach a pending create) | the file |
| `flush`, `fsync`, and every `commit` (the upload and its bookkeeping) | the file |
| `setattr` with a size (truncate) | the file |
| `rename` | source and target, when known, and every file with a write state below a renamed folder — locked together, in ascending inode order |
| `unlink` | the file, when known |
| `shutdown`'s flush of each dirty file | each file in turn |

`commit` never takes the `InodeLock` itself: its caller holds it. Nothing else takes it:
`lookup`, `getattr`, `read`, `write` and `readdir` do not.

**2. Lock order.** `InodeLock` → the file's `WriteState` mutex (`tokio::sync::Mutex`) →
`std::sync::Mutex`es. The `std` mutexes are held only for short sections with no `await`.
Never wait for an `InodeLock` while holding a `WriteState` mutex.

**3. Read your own writes.** A file with a write state in this mount (a pending create, or a
file open for writing) is read from that write state's buffer, by every handle — including a
read-only `open` from another descriptor — until the state is dropped at the last write
handle's `release`. Lookups and `getattr` already report the buffer's size
(`size_override`).

**4. A pending upload keeps its key.** `WriteState::pending` holds the idempotency key of an
upload whose outcome is unknown (the request timed out, the connection dropped, or the server
answered `5xx`). The next `commit` reuses that key; the key is cleared when an outcome is
known (success, `412`, any other `4xx`).
- **Whole-file buffer:** the next commit sends the *current* buffer under the pending key and
  compares the response's `content_sha256` with the SHA-256 of what it sent. A mismatch (or a
  missing hash) means the server replayed the earlier attempt: the mount records that result
  as the new base and uploads the current buffer once more, with a new key, conditional on
  the replayed ETag.
- **Append buffer:** appended bytes never change once written, so the next commit re-sends
  exactly the first `pending.sent_len` bytes under the pending key, then the rest (if any)
  with a new key conditional on the resulting ETag.

**5. The mount owns only its own folder.** `MountConfig::cache_dir` is a parent folder that
several mounts may share. At start a mount creates `cache_dir/mount-<random>/` holding a
marker file `.mindmount-mount` and takes an exclusive `flock` on it for its lifetime; content
and write buffers live only inside that folder. At start it removes sibling `mount-*`
folders only when they carry the marker *and* their lock can be taken (a crashed mount's
leftovers). It never removes anything else, and never `cache_dir` itself.

**6. Memory stays bounded.** Loading existing content into a write buffer (a partial write,
an append handle switching to whole-file, a truncate) copies version-pinned 1 MiB ranges
straight into the temp file — never the whole file in memory.

---

### Task 1: Test kit, mount crate skeleton, configuration and rejected names

**Files:**
- Create: `crates/mindmount-testkit/Cargo.toml`, `crates/mindmount-testkit/src/lib.rs`
- Modify: `crates/mindmount-server/tests/common/mod.rs` (replace the container bootstrap with a re-export), `crates/mindmount-server/Cargo.toml` (dev-dependency)
- Create: `crates/mindmount-mount/Cargo.toml`, `src/lib.rs`, `src/config.rs`, `src/names.rs`
- Modify: `Cargo.toml` (workspace members are `crates/*`; nothing to add unless the glob changed)

**Interfaces:**
- Produces (testkit): `mindmount_testkit::{env, TestEnv, BUCKET, TestServer}`;
  `TestServer::spawn() -> TestServer` (fields `base_url: String`, `tenant: String`);
  `TestServer::client(&self) -> Client` (root, open mode);
  `TestServer::client_as(&self, principal: &str, groups: &[&str]) -> Client`;
  `TestServer::set_acl(&self, path: &str, entries: &[(PrincipalType, &str, bool, bool)])`;
  `TestServer::link(&self, path: &str, target: &str)`;
  `TestServer::anchor(&self, path: &str)`.
- Produces (mount): `MountConfig`, `MountSettings`, `RejectedNames`, `NameCheck`,
  `check_new_name(rejected: &RejectedNames, root: &FsPath, parent: &FsPath, name: &str) -> NameCheck`,
  and (added in Task 2) `join_errno(PathError) -> Errno`.

- [ ] **Step 1: Create the test kit crate**

```bash
mkdir -p crates/mindmount-testkit/src
cat > crates/mindmount-testkit/Cargo.toml <<'EOF'
[package]
name = "mindmount-testkit"
version = "0.1.0"
edition.workspace = true
license.workspace = true
publish.workspace = true
EOF
cargo add -p mindmount-testkit --path crates/mindmount-server
cargo add -p mindmount-testkit --path crates/mindmount-client
cargo add -p mindmount-testkit --path crates/mindmount-proto
cargo add -p mindmount-testkit sqlx --features runtime-tokio,postgres,migrate
cargo add -p mindmount-testkit testcontainers-modules --features postgres,watchdog
cargo add -p mindmount-testkit tokio --features full
cargo add -p mindmount-testkit reqwest --features json
cargo add -p mindmount-testkit uuid --features v4
cargo add -p mindmount-server --dev --path crates/mindmount-testkit
```

`crates/mindmount-testkit/src/lib.rs` — move the body of `env()`, `TestEnv`, `BUCKET`,
`CONTAINER_IDS`, `atexit`, `remove_containers` and `wait_for_http` **verbatim** from
`crates/mindmount-server/tests/common/mod.rs` (lines from `pub const BUCKET` through the end of
`wait_for_http`) into this file, make them `pub`, then add the server and admin helpers:

```rust
//! Shared test infrastructure: one Postgres + s3mock per test process, and in-process
//! mindmount servers on random ports. Used by the server's and the mount's integration tests.

// (moved verbatim from mindmount-server/tests/common/mod.rs)
// pub const BUCKET … pub struct TestEnv … pub fn env() … async fn wait_for_http …

use mindmount_client::{Auth, Client};
use mindmount_proto::api::{AclEntry, CreateLinkRequest, PrincipalType, PutAnchorRequest, SetAclRequest};
use mindmount_proto::path::FsPath;
use mindmount_server::app::{build_state, serve_on};
use mindmount_server::config::{AuthConfig, AuthMode, BlobBackend, BlobConfig, Config, JobsConfig, Limits};
use uuid::Uuid;

/// Many servers share one Postgres (`max_connections` 100), so each gets a small pool.
const TEST_DB_MAX_CONNECTIONS: u32 = 8;

pub fn test_config() -> Config {
    let env = env();
    Config {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        database_url: env.app_db_url.clone(),
        auth: AuthConfig { mode: AuthMode::None, issuers: vec![], allow_hs256: false },
        blobs: BlobConfig {
            backend: BlobBackend::S3,
            bucket: env.bucket.clone(),
            region: "us-east-1".into(),
            endpoint: Some(env.s3_endpoint.clone()),
            force_path_style: true,
            prefix: "mindmount".into(),
        },
        limits: Limits { db_max_connections: TEST_DB_MAX_CONNECTIONS, ..Limits::default() },
        jobs: JobsConfig { enabled: false, ..JobsConfig::default() },
    }
}

/// An in-process server in open auth mode with a fresh tenant.
pub struct TestServer {
    pub base_url: String,
    pub tenant: String,
}

impl TestServer {
    pub async fn spawn() -> Self {
        let state = build_state(test_config()).await.expect("state");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(serve_on(listener, state));
        Self { base_url, tenant: format!("t-{}", Uuid::new_v4()) }
    }

    /// Root in this tenant: no identity headers, so the ACL does not apply.
    pub fn client(&self) -> Client {
        Client::new(self.base_url.clone(), self.open_auth(None, &[]))
    }

    pub fn client_as(&self, principal: &str, groups: &[&str]) -> Client {
        Client::new(self.base_url.clone(), self.open_auth(Some(principal), groups))
    }

    pub fn open_auth(&self, principal: Option<&str>, groups: &[&str]) -> Auth {
        Auth::Open {
            tenant: self.tenant.clone(),
            principal: principal.map(str::to_owned),
            groups: groups.iter().map(|g| (*g).to_owned()).collect(),
            scope: None,
        }
    }

    async fn admin(&self, method: reqwest::Method, route: &str, body: serde_json::Value) {
        let response = reqwest::Client::new()
            .request(method, format!("{}{route}", self.base_url))
            .header("x-mindmount-tenant", &self.tenant)
            .json(&body)
            .send()
            .await
            .expect("admin request");
        assert!(response.status().is_success(), "{route}: {}", response.text().await.unwrap());
    }

    /// `entries`: (principal type, id, can_read, can_write).
    pub async fn set_acl(&self, path: &str, entries: &[(PrincipalType, &str, bool, bool)]) {
        let request = SetAclRequest {
            path: FsPath::parse(path).unwrap(),
            entries: entries
                .iter()
                .map(|(principal_type, id, can_read, can_write)| AclEntry {
                    principal_type: *principal_type,
                    principal_id: (*id).to_owned(),
                    can_read: *can_read,
                    can_write: *can_write,
                })
                .collect(),
        };
        self.admin(reqwest::Method::PUT, "/v1/acl", serde_json::to_value(request).unwrap()).await;
    }

    pub async fn link(&self, path: &str, target: &str) {
        let request = CreateLinkRequest {
            path: FsPath::parse(path).unwrap(),
            target: FsPath::parse(target).unwrap(),
            traverse: false,
        };
        self.admin(reqwest::Method::POST, "/v1/links", serde_json::to_value(request).unwrap()).await;
    }

    pub async fn anchor(&self, path: &str) {
        let request = PutAnchorRequest { path: FsPath::parse(path).unwrap(), snapshots: None };
        self.admin(reqwest::Method::PUT, "/v1/anchors", serde_json::to_value(request).unwrap()).await;
    }
}
```

Add `serde_json` with `cargo add -p mindmount-testkit serde_json`.

In `crates/mindmount-server/tests/common/mod.rs`, delete the moved items and add at the top:

```rust
pub use mindmount_testkit::{BUCKET, TestEnv, env, test_config};
```

Then delete the server file's own `test_config` (now re-exported) and its
`TEST_DB_MAX_CONNECTIONS` if unused. Keep `TestApp`, `Actor` and every other helper.

- [ ] **Step 2: Run the server suite to prove the move changed nothing**

Run: `cargo test -p mindmount-server`
Expected: same pass count as before the move (359 workspace tests at Plan 3; Plan 4 adds more), 0 failed.

- [ ] **Step 3: Create the mount crate skeleton**

```bash
mkdir -p crates/mindmount-mount/src crates/mindmount-mount/tests
cat > crates/mindmount-mount/Cargo.toml <<'EOF'
[package]
name = "mindmount-mount"
version = "0.1.0"
edition.workspace = true
license.workspace = true
publish.workspace = true
EOF
cargo add -p mindmount-mount --path crates/mindmount-client
cargo add -p mindmount-mount --path crates/mindmount-proto
cargo add -p mindmount-mount bytes libc tempfile tracing globset base64 serde_json
cargo add -p mindmount-mount serde --features derive
cargo add -p mindmount-mount tokio --features rt-multi-thread,sync,time,fs,macros,signal,io-util
cargo add -p mindmount-mount tokio-util --features io
cargo add -p mindmount-mount uuid --features v4
cargo add -p mindmount-mount chrono
cargo add -p mindmount-mount fuser@=0.18.0 --target 'cfg(target_os = "linux")'
cargo add -p mindmount-mount --dev --path crates/mindmount-testkit
cargo add -p mindmount-mount --dev tokio --features full
```

`crates/mindmount-mount/src/lib.rs` (modules are added task by task; this is the final tree,
commented lines are uncommented by the task that creates the module):

```rust
//! A FUSE mount of an mindmount subtree. `core` holds all behaviour and has no FUSE types;
//! `adapter` and `runner` (Linux only) connect it to the kernel through `fuser`.

pub mod config;
pub mod names;
// pub mod errno;      // Task 2
// pub mod remote;     // Task 2
// pub mod notify;     // Task 3
// pub mod attr;       // Task 3
// pub mod inodes;     // Task 3
// pub mod meta;       // Task 3
// pub mod status;     // Task 3
// pub mod locks;      // Task 3
// pub mod workdir;    // Task 3
// pub mod content;    // Task 5
// pub mod buffer;     // Task 7
// pub mod prefetch;   // Task 11
// pub mod core;       // Task 3
// #[cfg(target_os = "linux")] pub mod adapter;  // Task 12
// #[cfg(target_os = "linux")] pub mod runner;   // Task 12

pub use config::{MountConfig, MountSettings};
```

- [ ] **Step 4: Write the failing configuration and name tests**

`crates/mindmount-mount/src/config.rs` (tests at the bottom; write them first, with
`MountConfig::new` and `RejectedNames::default` stubbed to `todo!()`):

```rust
use std::path::PathBuf;
use std::time::Duration;

use mindmount_proto::path::FsPath;
use serde::Deserialize;

use crate::names::RejectedNames;

pub const DEFAULT_ATTR_TTL: Duration = Duration::from_secs(1);
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_secs(1);
pub const DEFAULT_METADATA_FRESHNESS: Duration = Duration::from_secs(1);
pub const DEFAULT_CACHE_CAPACITY_BYTES: u64 = 1024 * 1024 * 1024;
pub const DEFAULT_WHOLE_FILE_MAX_BYTES: u64 = 8 * 1024 * 1024;
pub const DEFAULT_RANGE_CHUNK_BYTES: u64 = 1024 * 1024;
pub const DEFAULT_PREFETCH_INLINE_MAX_BYTES: u64 = 64 * 1024;
pub const DEFAULT_MAX_IN_FLIGHT: usize = 64;
pub const DEFAULT_SHUTDOWN_FLUSH_DEADLINE: Duration = Duration::from_secs(20);
pub const DEFAULT_ERROR_LOG_CAPACITY: usize = 100;
pub const DEFAULT_RECURSIVE_WINDOW: Duration = Duration::from_secs(2);
pub const DEFAULT_RECURSIVE_MIN_OPENDIRS: usize = 3;
/// Uploads up to this size are sent from memory, so the client can retry them.
pub const IN_MEMORY_UPLOAD_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Everything `MountCore` needs to know. Built by the CLI from flags and an optional TOML file.
#[derive(Debug, Clone)]
pub struct MountConfig {
    /// The server path shown at the mount point.
    pub root: FsPath,
    pub read_only: bool,
    /// Owner shown for every entry (the workload's user).
    pub uid: u32,
    pub gid: u32,
    pub attr_ttl: Duration,
    pub negative_ttl: Duration,
    pub metadata_freshness: Duration,
    /// Parent folder for this mount's own `mount-<random>/` work folder (content cache and
    /// write buffers). Shared safely by several mounts; never wiped (see "Concurrency model").
    pub cache_dir: PathBuf,
    pub cache_capacity_bytes: u64,
    pub whole_file_max_bytes: u64,
    pub range_chunk_bytes: u64,
    pub prefetch_inline_max_bytes: u64,
    pub max_in_flight: usize,
    pub shutdown_flush_deadline: Duration,
    pub error_log_capacity: usize,
    pub recursive_window: Duration,
    pub recursive_min_opendirs: usize,
    pub rejected_names: RejectedNames,
    /// Shown in the status file (server URL); informational.
    pub server_label: String,
    /// Read only to report the token's expiry in the status file.
    pub token_file: Option<PathBuf>,
}

impl MountConfig {
    pub fn new(root: FsPath, cache_dir: PathBuf, uid: u32, gid: u32) -> Self {
        Self {
            root,
            read_only: false,
            uid,
            gid,
            attr_ttl: DEFAULT_ATTR_TTL,
            negative_ttl: DEFAULT_NEGATIVE_TTL,
            metadata_freshness: DEFAULT_METADATA_FRESHNESS,
            cache_dir,
            cache_capacity_bytes: DEFAULT_CACHE_CAPACITY_BYTES,
            whole_file_max_bytes: DEFAULT_WHOLE_FILE_MAX_BYTES,
            range_chunk_bytes: DEFAULT_RANGE_CHUNK_BYTES,
            prefetch_inline_max_bytes: DEFAULT_PREFETCH_INLINE_MAX_BYTES,
            max_in_flight: DEFAULT_MAX_IN_FLIGHT,
            shutdown_flush_deadline: DEFAULT_SHUTDOWN_FLUSH_DEADLINE,
            error_log_capacity: DEFAULT_ERROR_LOG_CAPACITY,
            recursive_window: DEFAULT_RECURSIVE_WINDOW,
            recursive_min_opendirs: DEFAULT_RECURSIVE_MIN_OPENDIRS,
            rejected_names: RejectedNames::default(),
            server_label: String::new(),
            token_file: None,
        }
    }

    /// Applies a TOML `--config` file. Zero TTLs are rejected: TTL 0 made `ls -l` on 20k
    /// entries take 100k requests in the spike.
    pub fn apply(&mut self, settings: MountSettings) -> Result<(), String> {
        if let Some(ms) = settings.attr_ttl_ms {
            if ms == 0 {
                return Err("attr_ttl_ms must be greater than 0".into());
            }
            self.attr_ttl = Duration::from_millis(ms);
        }
        if let Some(ms) = settings.negative_ttl_ms {
            self.negative_ttl = Duration::from_millis(ms);
        }
        if let Some(ms) = settings.metadata_freshness_ms {
            if ms == 0 {
                return Err("metadata_freshness_ms must be greater than 0".into());
            }
            self.metadata_freshness = Duration::from_millis(ms);
        }
        if let Some(bytes) = settings.cache_capacity_bytes {
            self.cache_capacity_bytes = bytes;
        }
        if let Some(bytes) = settings.whole_file_max_bytes {
            self.whole_file_max_bytes = bytes;
        }
        if let Some(bytes) = settings.range_chunk_bytes {
            if bytes == 0 {
                return Err("range_chunk_bytes must be greater than 0".into());
            }
            self.range_chunk_bytes = bytes;
        }
        if let Some(n) = settings.max_in_flight {
            self.max_in_flight = n.max(1);
        }
        if let Some(secs) = settings.shutdown_flush_deadline_secs {
            self.shutdown_flush_deadline = Duration::from_secs(secs);
        }
        if let Some(patterns) = settings.rejected_names {
            self.rejected_names = RejectedNames::new(&patterns).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

/// The optional `--config` TOML file. Every field is optional.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MountSettings {
    pub attr_ttl_ms: Option<u64>,
    pub negative_ttl_ms: Option<u64>,
    pub metadata_freshness_ms: Option<u64>,
    pub cache_capacity_bytes: Option<u64>,
    pub whole_file_max_bytes: Option<u64>,
    pub range_chunk_bytes: Option<u64>,
    pub max_in_flight: Option<usize>,
    pub shutdown_flush_deadline_secs: Option<u64>,
    pub rejected_names: Option<Vec<String>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> MountConfig {
        MountConfig::new(FsPath::root(), PathBuf::from("/tmp/x"), 1000, 1000)
    }

    #[test]
    fn defaults_match_the_spec() {
        let c = config();
        assert_eq!(c.attr_ttl, Duration::from_secs(1));
        assert_eq!(c.negative_ttl, Duration::from_secs(1));
        assert_eq!(c.cache_capacity_bytes, 1 << 30);
        assert_eq!(c.whole_file_max_bytes, 8 << 20);
        assert_eq!(c.range_chunk_bytes, 1 << 20);
        assert_eq!(c.max_in_flight, 64);
        assert_eq!(c.shutdown_flush_deadline, Duration::from_secs(20));
        assert_eq!(c.error_log_capacity, 100);
    }

    #[test]
    fn settings_override_and_reject_zero_ttl() {
        let mut c = config();
        c.apply(MountSettings { attr_ttl_ms: Some(500), ..Default::default() }).unwrap();
        assert_eq!(c.attr_ttl, Duration::from_millis(500));
        assert!(c.apply(MountSettings { attr_ttl_ms: Some(0), ..Default::default() }).is_err());
    }

    #[test]
    fn settings_reject_unknown_keys() {
        assert!(toml_from_str("attr_ttl = 5").is_err());
    }

    fn toml_from_str(text: &str) -> Result<MountSettings, String> {
        // `toml` is a dev-dependency only for this test; the CLI parses the file.
        toml::from_str(text).map_err(|e| e.to_string())
    }
}
```

Add the dev-dependency: `cargo add -p mindmount-mount --dev toml`.

`crates/mindmount-mount/src/names.rs`:

```rust
use mindmount_proto::path::FsPath;
use globset::{Glob, GlobSet, GlobSetBuilder};

/// Dependency/build folders and editor scratch files. Matched against each name of a new
/// path below the mount root (spec "Rejected names").
pub const DEFAULT_REJECTED_NAMES: &[&str] = &[
    "node_modules", ".venv", "venv", "__pycache__", ".git", "target", ".tox",
    ".mypy_cache", ".pytest_cache", ".cache",
    "*.swp", "*.swo", "*~", ".#*", "4913",
];

/// The name reserved for the status folder at the mount root.
pub const STATUS_DIR_NAME: &str = ".mindmount";
/// Linux `NAME_MAX`.
pub const MAX_NAME_BYTES: usize = 255;

#[derive(Debug, Clone)]
pub struct RejectedNames {
    patterns: Vec<String>,
    set: GlobSet,
}

impl RejectedNames {
    pub fn new(patterns: &[impl AsRef<str>]) -> Result<Self, globset::Error> {
        let mut builder = GlobSetBuilder::new();
        for pattern in patterns {
            builder.add(Glob::new(pattern.as_ref())?);
        }
        Ok(Self {
            patterns: patterns.iter().map(|p| p.as_ref().to_owned()).collect(),
            set: builder.build()?,
        })
    }

    pub fn patterns(&self) -> &[String] {
        &self.patterns
    }

    pub fn matches(&self, name: &str) -> bool {
        self.set.is_match(name)
    }
}

impl Default for RejectedNames {
    fn default() -> Self {
        Self::new(DEFAULT_REJECTED_NAMES).expect("default patterns are valid globs")
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum NameCheck {
    Allowed,
    /// The name, or a folder above it below the mount root, matches a rejected pattern.
    Rejected,
    /// `.mindmount` directly under the mount root.
    Reserved,
    TooLong,
}

/// Decides whether a new entry named `name` may be created in folder `parent` (spec:
/// patterns apply only to creation; existing server entries with such names stay usable).
/// Runs before `FsPath::join`, which would reject a long name as an invalid path.
pub fn check_new_name(rejected: &RejectedNames, root: &FsPath, parent: &FsPath, name: &str) -> NameCheck {
    if name.len() > MAX_NAME_BYTES {
        return NameCheck::TooLong;
    }
    if parent == root && name == STATUS_DIR_NAME {
        return NameCheck::Reserved;
    }
    let parent_below_root = if parent.is_same_or_descendant_of(root) && parent != root {
        &parent.as_str()[root.child_prefix().len()..]
    } else {
        ""
    };
    let rejected_parent = parent_below_root
        .split('/')
        .filter(|segment| !segment.is_empty())
        .any(|segment| rejected.matches(segment));
    if rejected_parent || rejected.matches(name) {
        return NameCheck::Rejected;
    }
    NameCheck::Allowed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    fn check(root: &str, parent: &str, name: &str) -> NameCheck {
        check_new_name(&RejectedNames::default(), &p(root), &p(parent), name)
    }

    #[test]
    fn rejects_dependency_folders_and_anything_below_them() {
        assert_eq!(check("/", "/tools", "node_modules"), NameCheck::Rejected);
        assert_eq!(check("/", "/tools/node_modules/x", "index.js"), NameCheck::Rejected);
        assert_eq!(check("/", "/a", "__pycache__"), NameCheck::Rejected);
    }

    #[test]
    fn rejects_editor_scratch_files() {
        for name in [".x.md.swp", "x.md~", ".#x.md", "4913", ".x.swo"] {
            assert_eq!(check("/", "/a", name), NameCheck::Rejected, "{name}");
        }
    }

    #[test]
    fn allows_ordinary_names_and_temp_files() {
        for name in ["report.md", ".report.md.tmp", "tmpk2j3h4", "targets.csv"] {
            assert_eq!(check("/", "/a", name), NameCheck::Allowed, "{name}");
        }
    }

    #[test]
    fn only_names_below_the_root_count() {
        assert_eq!(check("/proj/target", "/proj/target", "out.txt"), NameCheck::Allowed);
        assert_eq!(check("/proj/target", "/proj/target/sub", "out.txt"), NameCheck::Allowed);
    }

    #[test]
    fn reserves_the_status_folder_at_the_root_only() {
        assert_eq!(check("/r", "/r", ".mindmount"), NameCheck::Reserved);
        assert_eq!(check("/r", "/r/a", ".mindmount"), NameCheck::Allowed);
    }

    #[test]
    fn rejects_names_longer_than_name_max() {
        assert_eq!(check("/", "/a", &"x".repeat(256)), NameCheck::TooLong);
        assert_eq!(check("/", "/a", &"x".repeat(255)), NameCheck::Allowed);
    }
}

/// `FsPath::join` errors as error numbers: a too-long path is `ENAMETOOLONG`, anything
/// else (`.`/`..`, NUL, empty) is `EINVAL`.
pub fn join_errno(error: mindmount_proto::path::PathError) -> crate::errno::Errno {
    use mindmount_proto::path::PathError;
    match error {
        PathError::TooLong | PathError::SegmentTooLong => crate::errno::Errno::ENAMETOOLONG,
        _ => crate::errno::Errno::EINVAL,
    }
}
```

`join_errno` references `crate::errno`, created in Task 2: add `join_errno` in Task 2 Step 3
(after `errno.rs` exists), not in this task.

- [ ] **Step 5: Run the tests, see them fail on the `todo!()`s, implement, see them pass**

Run: `cargo test -p mindmount-mount --lib`
Expected first: FAIL (`not yet implemented`). After filling in the code above: PASS (9 tests:
3 config, 6 names).

- [ ] **Step 6: Lint and commit**

```bash
cargo fmt --all && cargo clippy --all-targets -- -D warnings
cargo test -p mindmount-server -p mindmount-mount
git add crates/mindmount-testkit crates/mindmount-mount crates/mindmount-server Cargo.lock
git commit -m "feat(mindmount): mount crate skeleton, config, rejected names; shared test kit

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 2: Error mapping and the `Remote` client wrapper

**Files:**
- Create: `crates/mindmount-mount/src/errno.rs`, `crates/mindmount-mount/src/remote.rs`
- Modify: `crates/mindmount-mount/src/lib.rs` (uncomment `errno`, `remote`)

**Interfaces:**
- Consumes: the Plan 4 client contract (Prerequisites).
- Produces:
  - `pub struct Errno(pub i32)` with associated constants `ENOENT, EACCES, EEXIST, ENOTDIR,
    EISDIR, ENOTEMPTY, EINVAL, ENAMETOOLONG, EFBIG, EIO, ETIMEDOUT, ESTALE, EROFS, EPERM,
    ELOOP, EBADF, ENOSPC, EXDEV`; `Errno::name(self) -> &'static str`.
  - `pub enum Op { Lookup, List, Read, Save, ExclusiveCreate, Delete, Move }`.
  - `pub fn errno_for(error: &ClientError, op: Op) -> Errno`;
    `pub fn is_not_found(error: &ClientError) -> bool`;
    `pub fn is_version_conflict(error: &ClientError) -> bool`.
  - `pub struct Remote` with `Remote::new(client: Client, max_in_flight: usize)` and async
    methods `stat`, `list_page`, `get_if_changed`, `read_range`, `put`, `append`, `delete`,
    `move_path`, `read_batch_page` (signatures below); `counts() -> RequestCounts`;
    `health() -> Health`.
  - `pub struct RequestCounts { stat, list, get, range, put, append, delete, moves, read_batch: u64 }`
    with `total()`.
  - `pub struct Health { reachable: bool, last_success: Option<DateTime<Utc>>, last_error: Option<String> }`.

- [ ] **Step 1: Write the failing mapping tests**

`crates/mindmount-mount/src/errno.rs`:

```rust
use mindmount_client::ClientError;
use mindmount_proto::error::{ApiError, ErrorCode};

/// An error number for the kernel. Values come from `libc`, so they are right on each target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Errno(pub i32);

macro_rules! errnos {
    ($($name:ident),* $(,)?) => {
        impl Errno {
            $(pub const $name: Errno = Errno(libc::$name);)*

            pub fn name(self) -> &'static str {
                $(if self == Self::$name { return stringify!($name); })*
                "EUNKNOWN"
            }
        }
    };
}

errnos!(
    ENOENT, EACCES, EEXIST, ENOTDIR, EISDIR, ENOTEMPTY, EINVAL, ENAMETOOLONG, EFBIG, EIO,
    ETIMEDOUT, ESTALE, EROFS, EPERM, ELOOP, EBADF, ENOSPC, EXDEV,
);

/// What the mount was doing; decides what a `412` means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Lookup,
    List,
    /// A version-pinned read (`If-Match` on `GET`).
    Read,
    /// An upload or append conditional on the base ETag.
    Save,
    /// An `O_EXCL` create (`If-None-Match: *`).
    ExclusiveCreate,
    Delete,
    Move,
}

/// Maps a client error to an error number (spec "Errors and failures").
pub fn errno_for(error: &ClientError, op: Op) -> Errno {
    match error {
        ClientError::Timeout => Errno::ETIMEDOUT,
        ClientError::Http(e) if e.is_timeout() => Errno::ETIMEDOUT,
        ClientError::Api { status, error } => api_errno(*status, error.as_ref(), op),
        // The token file is unreadable or holds no usable token: the mount cannot act.
        ClientError::TokenFile(_) | ClientError::InvalidToken => Errno::EACCES,
        ClientError::Http(_) | ClientError::Decode(_) | ClientError::MissingHeader(_) => Errno::EIO,
    }
}

fn api_errno(status: u16, error: Option<&ApiError>, op: Op) -> Errno {
    let conflict = || match op {
        Op::ExclusiveCreate => Errno::EEXIST,
        Op::Read | Op::Save | Op::Delete | Op::Move => Errno::ESTALE,
        Op::Lookup | Op::List => Errno::EIO,
    };
    match error.map(|e| e.code) {
        Some(ErrorCode::NotFound) => Errno::ENOENT,
        Some(ErrorCode::Forbidden | ErrorCode::Unauthenticated) => Errno::EACCES,
        Some(ErrorCode::AlreadyExists | ErrorCode::ExternalKeyConflict) => Errno::EEXIST,
        Some(ErrorCode::NotADirectory) => Errno::ENOTDIR,
        Some(ErrorCode::IsADirectory) => Errno::EISDIR,
        Some(ErrorCode::LinkLoop) => Errno::ELOOP,
        Some(ErrorCode::TooLarge) => Errno::EFBIG,
        Some(ErrorCode::InvalidPath | ErrorCode::InvalidRequest) => Errno::EINVAL,
        Some(ErrorCode::VersionConflict) => conflict(),
        Some(ErrorCode::Unavailable | ErrorCode::Internal) => Errno::EIO,
        None => match status {
            404 => Errno::ENOENT,
            401 | 403 => Errno::EACCES,
            409 => Errno::EEXIST,
            412 => conflict(),
            413 => Errno::EFBIG,
            400 => Errno::EINVAL,
            _ => Errno::EIO,
        },
    }
}

/// A real `404`: the only error that may be cached as absence.
pub fn is_not_found(error: &ClientError) -> bool {
    matches!(error, ClientError::Api { status: 404, .. })
}

pub fn is_version_conflict(error: &ClientError) -> bool {
    matches!(error, ClientError::Api { status: 412, .. })
        || error.code() == Some(ErrorCode::VersionConflict)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api(status: u16, code: Option<ErrorCode>) -> ClientError {
        ClientError::Api {
            status,
            error: code.map(|code| ApiError {
                code,
                message: String::new(),
                path: None,
                request_id: String::new(),
                item_index: None,
                redacted: None,
            }),
        }
    }

    #[test]
    fn maps_the_spec_table() {
        let cases = [
            (api(404, Some(ErrorCode::NotFound)), Op::Lookup, Errno::ENOENT),
            (api(403, Some(ErrorCode::Forbidden)), Op::Save, Errno::EACCES),
            (api(401, Some(ErrorCode::Unauthenticated)), Op::Lookup, Errno::EACCES),
            (api(412, Some(ErrorCode::VersionConflict)), Op::Save, Errno::ESTALE),
            (api(412, Some(ErrorCode::VersionConflict)), Op::Read, Errno::ESTALE),
            (api(412, Some(ErrorCode::VersionConflict)), Op::Move, Errno::ESTALE),
            (api(412, Some(ErrorCode::VersionConflict)), Op::ExclusiveCreate, Errno::EEXIST),
            (api(409, Some(ErrorCode::NotADirectory)), Op::Save, Errno::ENOTDIR),
            (api(409, Some(ErrorCode::IsADirectory)), Op::Save, Errno::EISDIR),
            (api(409, Some(ErrorCode::AlreadyExists)), Op::Move, Errno::EEXIST),
            (api(400, Some(ErrorCode::InvalidPath)), Op::Save, Errno::EINVAL),
            (api(413, Some(ErrorCode::TooLarge)), Op::Save, Errno::EFBIG),
            (api(503, Some(ErrorCode::Unavailable)), Op::Lookup, Errno::EIO),
            (api(502, None), Op::Lookup, Errno::EIO),
            (api(412, None), Op::Save, Errno::ESTALE),
            (ClientError::Timeout, Op::Lookup, Errno::ETIMEDOUT),
        ];
        for (error, op, expected) in cases {
            assert_eq!(errno_for(&error, op), expected, "{error:?} during {op:?}");
        }
    }

    #[test]
    fn only_a_real_404_is_absence() {
        assert!(is_not_found(&api(404, Some(ErrorCode::NotFound))));
        assert!(!is_not_found(&api(503, None)));
        assert!(!is_not_found(&ClientError::Timeout));
    }

    #[test]
    fn names_are_printable() {
        assert_eq!(Errno::ESTALE.name(), "ESTALE");
        assert_eq!(Errno(-1).name(), "EUNKNOWN");
    }
}
```

- [ ] **Step 2: Run the mapping tests**

Run: `cargo test -p mindmount-mount --lib errno`
Expected: PASS (3 tests). (They compile only once `errno` is uncommented in `lib.rs`.)

- [ ] **Step 3: Add `join_errno` to `names.rs`, then write `Remote`**

Append the `join_errno` function shown at the end of Task 1's `names.rs` listing (it needs
`crate::errno`, which now exists), with this test in `names.rs`'s test module:

```rust
#[test]
fn long_and_invalid_joins_map_to_errnos() {
    let error = FsPath::root().join(&"x".repeat(256)).unwrap_err();
    assert_eq!(join_errno(error), crate::errno::Errno::ENAMETOOLONG);
    let error = FsPath::root().join("..").unwrap_err();
    assert_eq!(join_errno(error), crate::errno::Errno::EINVAL);
}
```

`crates/mindmount-mount/src/remote.rs`. The only module that imports the client's request
types; every request goes through `call`, which takes an in-flight permit, counts the request
and records health.

```rust
use std::future::Future;
use std::ops::Range;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use mindmount_client::{
    Client, ClientError, Fetched, ReadBatchPage, ReadBatchPrefixRequest, WriteCondition,
    WriteOptions, reqwest,
};
use mindmount_proto::api::MoveRequest;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, ListResponse};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use tokio::sync::Semaphore;
use uuid::Uuid;

pub type RemoteResult<T> = Result<T, ClientError>;

/// The server's list page size (spec: list pages of 1,000).
pub const LIST_PAGE_SIZE: usize = 1000;

#[derive(Debug, Clone, Copy)]
pub enum RequestKind { Stat, List, Get, Range, Put, Append, Delete, Move, ReadBatch }

#[derive(Debug, Default)]
struct Counters {
    stat: AtomicU64, list: AtomicU64, get: AtomicU64, range: AtomicU64, put: AtomicU64,
    append: AtomicU64, delete: AtomicU64, moves: AtomicU64, read_batch: AtomicU64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RequestCounts {
    pub stat: u64, pub list: u64, pub get: u64, pub range: u64, pub put: u64,
    pub append: u64, pub delete: u64, pub moves: u64, pub read_batch: u64,
}

impl RequestCounts {
    pub fn total(&self) -> u64 {
        self.stat + self.list + self.get + self.range + self.put + self.append + self.delete
            + self.moves + self.read_batch
    }

    /// Requests made since `earlier`.
    pub fn since(&self, earlier: &RequestCounts) -> RequestCounts {
        RequestCounts {
            stat: self.stat - earlier.stat, list: self.list - earlier.list,
            get: self.get - earlier.get, range: self.range - earlier.range,
            put: self.put - earlier.put, append: self.append - earlier.append,
            delete: self.delete - earlier.delete, moves: self.moves - earlier.moves,
            read_batch: self.read_batch - earlier.read_batch,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Health {
    pub reachable: bool,
    pub last_success: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}

pub struct Remote {
    client: Client,
    permits: Semaphore,
    counters: Counters,
    health: Mutex<Health>,
}

impl Remote {
    pub fn new(client: Client, max_in_flight: usize) -> Self {
        Self {
            client,
            permits: Semaphore::new(max_in_flight),
            counters: Counters::default(),
            health: Mutex::new(Health::default()),
        }
    }

    async fn call<T>(&self, kind: RequestKind, request: impl Future<Output = RemoteResult<T>>) -> RemoteResult<T> {
        let _permit = self.permits.acquire().await.expect("the semaphore is never closed");
        self.counter(kind).fetch_add(1, Ordering::Relaxed);
        let result = request.await;
        self.record(&result);
        result
    }

    fn counter(&self, kind: RequestKind) -> &AtomicU64 {
        let c = &self.counters;
        match kind {
            RequestKind::Stat => &c.stat, RequestKind::List => &c.list, RequestKind::Get => &c.get,
            RequestKind::Range => &c.range, RequestKind::Put => &c.put, RequestKind::Append => &c.append,
            RequestKind::Delete => &c.delete, RequestKind::Move => &c.moves,
            RequestKind::ReadBatch => &c.read_batch,
        }
    }

    /// Any HTTP answer below 500 proves the server is reachable.
    fn record<T>(&self, result: &RemoteResult<T>) {
        let mut health = self.health.lock().unwrap();
        match result {
            Ok(_) | Err(ClientError::Api { status: 0..=499, .. }) => {
                health.reachable = true;
                health.last_success = Some(Utc::now());
            }
            Err(error) => {
                health.reachable = false;
                health.last_error = Some(format!("{} {error}", Utc::now().to_rfc3339()));
            }
        }
    }

    pub fn counts(&self) -> RequestCounts {
        let c = &self.counters;
        let load = |a: &AtomicU64| a.load(Ordering::Relaxed);
        RequestCounts {
            stat: load(&c.stat), list: load(&c.list), get: load(&c.get), range: load(&c.range),
            put: load(&c.put), append: load(&c.append), delete: load(&c.delete),
            moves: load(&c.moves), read_batch: load(&c.read_batch),
        }
    }

    pub fn health(&self) -> Health {
        self.health.lock().unwrap().clone()
    }

    pub async fn stat(&self, path: &FsPath) -> RemoteResult<EntryMeta> {
        self.call(RequestKind::Stat, self.client.stat(path)).await
    }

    pub async fn list_page(&self, path: &FsPath, cursor: Option<&str>) -> RemoteResult<ListResponse> {
        self.call(RequestKind::List, self.client.list(path, cursor, Some(LIST_PAGE_SIZE))).await
    }

    pub async fn get_if_changed(&self, path: &FsPath, if_none_match: Option<&str>) -> RemoteResult<Fetched> {
        self.call(RequestKind::Get, self.client.get_if_changed(path, if_none_match)).await
    }

    pub async fn read_range(&self, path: &FsPath, range: Range<u64>, if_match: &str) -> RemoteResult<Bytes> {
        self.call(RequestKind::Range, self.client.read_range(path, range, if_match)).await
    }

    /// `content_length` must be set for a streamed body (its upload deadline comes from it).
    pub async fn put(&self, path: &FsPath, body: reqwest::Body, content_length: Option<u64>, condition: WriteCondition, key: Uuid) -> RemoteResult<EntryMeta> {
        let options = WriteOptions { condition, idempotency_key: Some(key), media_type: None, content_length };
        self.call(RequestKind::Put, self.client.put_with(path, body, &options)).await
    }

    pub async fn append(&self, path: &FsPath, bytes: Bytes, base_size: u64, if_match: &str, key: Uuid) -> RemoteResult<EntryMeta> {
        self.call(RequestKind::Append, self.client.append(path, bytes, base_size, if_match, key)).await
    }

    pub async fn delete(&self, path: &FsPath, if_match: Option<String>, key: Uuid) -> RemoteResult<()> {
        let condition = if_match.map_or(WriteCondition::None, WriteCondition::IfMatch);
        let options = WriteOptions { condition, idempotency_key: Some(key), media_type: None, content_length: None };
        self.call(RequestKind::Delete, self.client.delete_with(path, &options)).await
    }

    pub async fn move_path(&self, from: &FsPath, to: &FsPath, overwrite: bool, target_if_match: Option<String>, key: Uuid) -> RemoteResult<()> {
        let request = MoveRequest { from: from.clone(), to: to.clone(), overwrite, target_if_match };
        self.call(RequestKind::Move, self.client.move_with(&request, Some(key))).await.map(|_| ())
    }

    pub async fn read_batch_page(&self, prefix: &FsPath, cursor: Option<String>, inline_max_bytes: u64) -> RemoteResult<ReadBatchPage> {
        let request = ReadBatchPrefixRequest { prefix: prefix.clone(), cursor, inline_max_bytes, max_bytes: None };
        self.call(RequestKind::ReadBatch, self.client.read_batch_page(&request)).await
    }
}
```

If Plan 4 made `MoveRequest` gain other fields, build it with `..` defaults per Plan 4's
"Produces for Plan 5" section.

- [ ] **Step 4: Write the `Remote` test (real server, in-flight limit, counts, health)**

`crates/mindmount-mount/tests/remote.rs`:

```rust
use std::sync::Arc;
use std::time::{Duration, Instant};

use mindmount_client::{Auth, Client, ClientConfig, RetryPolicy};
use mindmount_mount::remote::Remote;
use mindmount_proto::path::FsPath;
use mindmount_testkit::TestServer;

fn p(raw: &str) -> FsPath {
    FsPath::parse(raw).unwrap()
}

#[tokio::test]
async fn counts_requests_and_records_health() {
    let server = TestServer::spawn().await;
    server.client().put(&p("/a.txt"), "hi", None).await.unwrap();
    let remote = Remote::new(server.client(), 8);

    remote.stat(&p("/a.txt")).await.unwrap();
    assert!(remote.stat(&p("/missing")).await.is_err());
    remote.list_page(&p("/"), None).await.unwrap();

    let counts = remote.counts();
    assert_eq!((counts.stat, counts.list, counts.total()), (2, 1, 3));
    assert!(remote.health().reachable, "a 404 still proves the server is reachable");
}

#[tokio::test]
async fn an_unreachable_server_is_reported_and_fails_fast() {
    // Nothing listens on this port: connection refused.
    let config = ClientConfig {
        request_timeout: Duration::from_secs(2),
        connect_timeout: Duration::from_secs(1),
        stall_timeout: Duration::from_secs(2),
        min_upload_bytes_per_sec: 1 << 20,
        retry: RetryPolicy { attempts: 1, delays: vec![] },
    };
    let client = Client::with_config("http://127.0.0.1:9", Auth::Open {
        tenant: "t".into(), principal: None, groups: vec![], scope: None,
    }, config);
    let remote = Remote::new(client, 8);
    let started = Instant::now();
    assert!(remote.stat(&p("/a")).await.is_err());
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(!remote.health().reachable);
}

#[tokio::test]
async fn limits_requests_in_flight() {
    let server = TestServer::spawn().await;
    server.client().put(&p("/a.txt"), "hi", None).await.unwrap();
    let remote = Arc::new(Remote::new(server.client(), 1));
    let tasks: Vec<_> = (0..10)
        .map(|_| {
            let remote = remote.clone();
            tokio::spawn(async move { remote.stat(&p("/a.txt")).await.unwrap() })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(remote.counts().stat, 10);
}
```

> `ClientConfig` field names are Plan 4's final surface.

- [ ] **Step 5: Run**

Run: `cargo test -p mindmount-mount`
Expected: PASS (unit tests from Tasks 1–2, plus 3 `remote` tests).

- [ ] **Step 6: Lint and commit**

```bash
cargo fmt --all && cargo clippy --all-targets -- -D warnings
git add crates/mindmount-mount Cargo.lock
git commit -m "feat(mindmount): mount error mapping and request-counting client wrapper

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---
### Task 3: Core skeleton — inodes, attributes, metadata records, status inodes, lookup

**Files:**
- Create: `src/notify.rs`, `src/attr.rs`, `src/inodes.rs`, `src/meta.rs`, `src/status.rs`,
  `src/locks.rs`, `src/workdir.rs`, `src/core/mod.rs`, `src/core/lookup.rs`
- Create: `tests/common/mod.rs`, `tests/lookup.rs`, `tests/workdir.rs`
- Modify: `src/lib.rs` (uncomment `notify`, `attr`, `inodes`, `meta`, `status`, `core`; add
  `pub mod locks; pub mod workdir;`; add re-exports)

**Interfaces:**
- Consumes: `Remote`, `Errno`, `errno_for`, `is_not_found`, `join_errno`, `MountConfig`,
  `STATUS_DIR_NAME`.
- Produces: the Core API types (`Ino`, `ROOT_INO`, `STATUS_DIR_INO`, `ERRORS_FILE_INO`,
  `STATUS_FILE_INO`, `FIRST_DYNAMIC_INO`, `Kind`, `Attr`, `Entry`, `Lookup`, `Owner`);
  `KernelNotifier` (`inval_inode(&self, ino: Ino)`, `inval_entry(&self, parent: Ino, name: &str)`),
  `NoopNotifier`, `RecordingNotifier` (`invalidated_inodes() -> Vec<Ino>`);
  `InodeTable`, `Inode`, `Origin`; `MetaCache`; `ErrorLog`, `token_expiry`;
  `MountCore::{new, lookup, getattr, readlink, request_counts, error_log_text, work_dir}`;
  `InodeLocks` (`lock(ino) -> InodeGuard`, `lock_all(&[Ino]) -> Vec<InodeGuard>`),
  `type InodeGuard = tokio::sync::OwnedMutexGuard<()>`;
  `MountDir::{create(parent: &Path) -> io::Result<MountDir>, path(&self) -> &Path}` and
  `MOUNT_DIR_PREFIX`, `MOUNT_DIR_MARKER`;
  crate-private helpers on `MountCore` used by later tasks: `owner`, `path_of`, `child_path`,
  `entry`, `new_fh`, `record_meta`, `fetch_meta`, `local_entry`, `size_override`,
  `log_failure`, `virtual_entry`, `render_status`,
  `lock_inode(&self, ino: Ino) -> InodeGuard`, `lock_inodes(&self, inos: &[Ino]) -> Vec<InodeGuard>`
  (plan "Concurrency model" rules 1–2).

- [ ] **Step 1: Notifier, attributes, inode table, metadata records**

`src/notify.rs`:

```rust
use std::sync::Mutex;

use crate::attr::Ino;

/// Tells the kernel to drop what it cached. The adapter implements it over `fuser::Notifier`.
/// `inval_inode` drops *attributes only* (FUSE offset -1), which is safe to call while a
/// request for the same inode is in flight; cached pages are dropped by opening the file
/// without `FOPEN_KEEP_CACHE` (the kernel invalidates them on open).
pub trait KernelNotifier: Send + Sync {
    fn inval_inode(&self, ino: Ino);
    fn inval_entry(&self, parent: Ino, name: &str);
}

pub struct NoopNotifier;

impl KernelNotifier for NoopNotifier {
    fn inval_inode(&self, _ino: Ino) {}
    fn inval_entry(&self, _parent: Ino, _name: &str) {}
}

/// Test notifier: remembers every call.
#[derive(Default)]
pub struct RecordingNotifier {
    inodes: Mutex<Vec<Ino>>,
    entries: Mutex<Vec<(Ino, String)>>,
}

impl RecordingNotifier {
    pub fn invalidated_inodes(&self) -> Vec<Ino> {
        self.inodes.lock().unwrap().clone()
    }

    pub fn invalidated_entries(&self) -> Vec<(Ino, String)> {
        self.entries.lock().unwrap().clone()
    }
}

impl KernelNotifier for RecordingNotifier {
    fn inval_inode(&self, ino: Ino) {
        self.inodes.lock().unwrap().push(ino);
    }

    fn inval_entry(&self, parent: Ino, name: &str) {
        self.entries.lock().unwrap().push((parent, name.to_owned()));
    }
}
```

`src/attr.rs`:

```rust
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, NodeKind};

pub type Ino = u64;
pub const ROOT_INO: Ino = 1;
pub const STATUS_DIR_INO: Ino = 2;
pub const ERRORS_FILE_INO: Ino = 3;
pub const STATUS_FILE_INO: Ino = 4;
pub const FIRST_DYNAMIC_INO: Ino = 16;

pub const FILE_WRITABLE_MODE: u16 = 0o644;
pub const FILE_READ_ONLY_MODE: u16 = 0o444;
pub const DIR_WRITABLE_MODE: u16 = 0o755;
pub const DIR_READ_ONLY_MODE: u16 = 0o555;
pub const SYMLINK_MODE: u16 = 0o777;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
}

impl Kind {
    pub fn of(meta: &EntryMeta) -> Kind {
        match meta.kind {
            NodeKind::File => Kind::File,
            NodeKind::Dir => Kind::Dir,
            NodeKind::Link => Kind::Symlink,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Attr {
    pub ino: Ino,
    pub kind: Kind,
    pub size: u64,
    pub mtime: SystemTime,
    pub perm: u16,
    pub uid: u32,
    pub gid: u32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Entry {
    pub attr: Attr,
    pub ttl: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Lookup {
    Found(Entry),
    /// `cache_for` is the negative TTL; only a real `404` produces this.
    NotFound { cache_for: Duration },
}

#[derive(Debug, Clone, Copy)]
pub struct Owner {
    pub uid: u32,
    pub gid: u32,
    /// `--read-only`: every entry shows without write bits.
    pub read_only: bool,
}

pub fn mode_for(kind: Kind, can_write: bool, owner: Owner) -> u16 {
    let writable = can_write && !owner.read_only;
    match (kind, writable) {
        (Kind::File, true) => FILE_WRITABLE_MODE,
        (Kind::File, false) => FILE_READ_ONLY_MODE,
        (Kind::Dir, true) => DIR_WRITABLE_MODE,
        (Kind::Dir, false) => DIR_READ_ONLY_MODE,
        (Kind::Symlink, _) => SYMLINK_MODE,
    }
}

pub fn mtime_of(meta: &EntryMeta) -> SystemTime {
    meta.modified_at
        .and_then(|t| u64::try_from(t.timestamp_millis()).ok())
        .map_or(UNIX_EPOCH, |ms| UNIX_EPOCH + Duration::from_millis(ms))
}

impl Attr {
    pub fn new(ino: Ino, kind: Kind, size: u64, mtime: SystemTime, can_write: bool, owner: Owner) -> Attr {
        Attr { ino, kind, size, mtime, perm: mode_for(kind, can_write, owner), uid: owner.uid, gid: owner.gid }
    }

    /// `link_text` is the symlink's `readlink` text; its length is the symlink's size.
    pub fn from_meta(ino: Ino, meta: &EntryMeta, link_text: Option<&str>, owner: Owner) -> Attr {
        let kind = Kind::of(meta);
        let size = match kind {
            Kind::File => meta.size_bytes.and_then(|s| u64::try_from(s).ok()).unwrap_or(0),
            Kind::Symlink => link_text.map_or(0, |t| t.len() as u64),
            Kind::Dir => 0,
        };
        Attr::new(ino, kind, size, mtime_of(meta), meta.can_write, owner)
    }
}

/// The `readlink` text for a link at `link` pointing at `target`: relative to the link's
/// folder when the target is inside the mount root, else the absolute server path (the
/// symlink then dangles; spec "Links").
pub fn link_text(link: &FsPath, target: &FsPath, root: &FsPath) -> String {
    if !target.is_same_or_descendant_of(root) {
        return target.as_str().to_owned();
    }
    let from: Vec<String> = link
        .parent()
        .map(|parent| parent.segments().map(str::to_owned).collect())
        .unwrap_or_default();
    let to: Vec<&str> = target.segments().collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a.as_str() == **b).count();
    let mut parts: Vec<&str> = vec![".."; from.len() - common];
    parts.extend(&to[common..]);
    if parts.is_empty() { ".".to_owned() } else { parts.join("/") }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    #[test]
    fn link_text_is_relative_inside_the_root() {
        assert_eq!(link_text(&p("/l"), &p("/docs"), &FsPath::root()), "docs");
        assert_eq!(link_text(&p("/a/b/l"), &p("/a/x/y.md"), &FsPath::root()), "../x/y.md");
        assert_eq!(link_text(&p("/r/a/l"), &p("/r/a/b"), &p("/r")), "b");
    }

    #[test]
    fn link_text_outside_the_root_is_absolute() {
        assert_eq!(link_text(&p("/r/l"), &p("/elsewhere/x"), &p("/r")), "/elsewhere/x");
    }

    #[test]
    fn modes_follow_can_write_and_read_only() {
        let owner = Owner { uid: 1, gid: 1, read_only: false };
        assert_eq!(mode_for(Kind::File, true, owner), 0o644);
        assert_eq!(mode_for(Kind::File, false, owner), 0o444);
        assert_eq!(mode_for(Kind::Dir, false, owner), 0o555);
        let read_only = Owner { read_only: true, ..owner };
        assert_eq!(mode_for(Kind::Dir, true, read_only), 0o555);
    }
}
```

`src/inodes.rs`:

```rust
use std::collections::{BTreeSet, HashMap};

use mindmount_proto::path::FsPath;

use crate::attr::{FIRST_DYNAMIC_INO, Ino, Kind, ROOT_INO};

/// Where an inode's truth lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// On the server (or believed to be).
    Server,
    /// `mkdir` in this mount; nothing on the server yet (spec "Folders").
    LocalFolder,
    /// A plain create not uploaded yet (spec "Creating").
    PendingCreate,
}

#[derive(Debug, Clone)]
pub struct Inode {
    pub path: FsPath,
    pub kind: Kind,
    pub origin: Origin,
    /// Unlinked or replaced while open: handles keep working, nothing is uploaded.
    pub orphaned: bool,
}

/// Inode numbers ↔ server paths. Inodes live for the mount's lifetime (`forget` is
/// ignored); a rename moves the path, so open handles follow the file.
pub struct InodeTable {
    by_ino: HashMap<Ino, Inode>,
    by_path: HashMap<FsPath, Ino>,
    local: BTreeSet<FsPath>,
    next: Ino,
}

impl InodeTable {
    pub fn new(root: FsPath) -> Self {
        let mut table = Self {
            by_ino: HashMap::new(),
            by_path: HashMap::new(),
            local: BTreeSet::new(),
            next: FIRST_DYNAMIC_INO,
        };
        table.by_path.insert(root.clone(), ROOT_INO);
        table.by_ino.insert(ROOT_INO, Inode { path: root, kind: Kind::Dir, origin: Origin::Server, orphaned: false });
        table
    }

    /// The inode for a path, created on first sight. Updates the kind (a path can change
    /// from file to folder remotely).
    pub fn ino_for(&mut self, path: &FsPath, kind: Kind) -> Ino {
        if let Some(&ino) = self.by_path.get(path) {
            if let Some(inode) = self.by_ino.get_mut(&ino) {
                inode.kind = kind;
            }
            return ino;
        }
        let ino = self.next;
        self.next += 1;
        self.by_path.insert(path.clone(), ino);
        self.by_ino.insert(ino, Inode { path: path.clone(), kind, origin: Origin::Server, orphaned: false });
        ino
    }

    pub fn add_local(&mut self, path: &FsPath, kind: Kind, origin: Origin) -> Ino {
        let ino = self.ino_for(path, kind);
        if let Some(inode) = self.by_ino.get_mut(&ino) {
            inode.origin = origin;
            inode.orphaned = false;
        }
        self.local.insert(path.clone());
        ino
    }

    pub fn get(&self, ino: Ino) -> Option<&Inode> {
        self.by_ino.get(&ino)
    }

    pub fn find(&self, path: &FsPath) -> Option<Ino> {
        self.by_path.get(path).copied()
    }

    /// The path now exists on the server, and so do its local ancestor folders (implicitly).
    pub fn mark_on_server(&mut self, path: &FsPath) {
        for candidate in path.ancestors_and_self() {
            if self.local.remove(&candidate)
                && let Some(ino) = self.by_path.get(&candidate)
                && let Some(inode) = self.by_ino.get_mut(ino)
            {
                inode.origin = Origin::Server;
            }
        }
    }

    /// Local entries (empty folders, pending creates) directly inside `parent`.
    pub fn local_children(&self, parent: &FsPath) -> Vec<Ino> {
        self.local
            .iter()
            .filter(|path| path.parent().as_ref() == Some(parent))
            .filter_map(|path| self.by_path.get(path).copied())
            .collect()
    }

    pub fn has_local_descendants(&self, folder: &FsPath) -> bool {
        self.local.iter().any(|path| path != folder && path.is_same_or_descendant_of(folder))
    }

    /// Moves `from` and everything below it to `to`. Returns the inode that was at `to`,
    /// now orphaned (a replaced open file keeps its handles, spec "Writing").
    pub fn rename(&mut self, from: &FsPath, to: &FsPath) -> Option<Ino> {
        let replaced = self.detach(to);
        let moved: Vec<(FsPath, Ino)> = self
            .by_path
            .iter()
            .filter(|(path, _)| path.is_same_or_descendant_of(from))
            .map(|(path, ino)| (path.clone(), *ino))
            .collect();
        for (old, ino) in moved {
            let new = old.rebase(from, to);
            self.by_path.remove(&old);
            if self.local.remove(&old) {
                self.local.insert(new.clone());
            }
            self.by_path.insert(new.clone(), ino);
            if let Some(inode) = self.by_ino.get_mut(&ino) {
                inode.path = new;
            }
        }
        replaced
    }

    /// Unmaps `path`; the inode is kept as an orphan for its open handles.
    pub fn detach(&mut self, path: &FsPath) -> Option<Ino> {
        let ino = self.by_path.remove(path)?;
        self.local.remove(path);
        if let Some(inode) = self.by_ino.get_mut(&ino) {
            inode.orphaned = true;
        }
        Some(ino)
    }

    /// Forgets a local folder entirely (`rmdir` of an empty local folder).
    pub fn remove_local(&mut self, path: &FsPath) {
        if let Some(ino) = self.by_path.remove(path) {
            self.by_ino.remove(&ino);
        }
        self.local.remove(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    #[test]
    fn inodes_are_stable_per_path() {
        let mut table = InodeTable::new(FsPath::root());
        let a = table.ino_for(&p("/a"), Kind::File);
        assert_eq!(table.ino_for(&p("/a"), Kind::File), a);
        assert!(a >= FIRST_DYNAMIC_INO);
        assert_eq!(table.find(&FsPath::root()), Some(ROOT_INO));
    }

    #[test]
    fn rename_moves_a_subtree_and_orphans_the_replaced_target() {
        let mut table = InodeTable::new(FsPath::root());
        let dir = table.ino_for(&p("/d"), Kind::Dir);
        let child = table.ino_for(&p("/d/x"), Kind::File);
        let target = table.ino_for(&p("/e"), Kind::Dir);
        assert_eq!(table.rename(&p("/d"), &p("/e")), Some(target));
        assert_eq!(table.find(&p("/e")), Some(dir));
        assert_eq!(table.find(&p("/e/x")), Some(child));
        assert_eq!(table.get(child).unwrap().path, p("/e/x"));
        assert!(table.get(target).unwrap().orphaned);
    }

    #[test]
    fn local_folders_turn_into_server_folders_when_a_file_lands_inside() {
        let mut table = InodeTable::new(FsPath::root());
        let out = table.add_local(&p("/out"), Kind::Dir, Origin::LocalFolder);
        assert_eq!(table.local_children(&FsPath::root()), vec![out]);
        table.mark_on_server(&p("/out/a.txt"));
        assert_eq!(table.get(out).unwrap().origin, Origin::Server);
        assert!(table.local_children(&FsPath::root()).is_empty());
    }
}
```

`src/meta.rs`:

```rust
use std::collections::HashMap;
use std::time::{Duration, Instant};

use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;

/// Server metadata per path, with the time it was fetched. Keyed by the path the mount
/// asked for (a listing through a link shows entries at the requested path).
pub struct MetaCache {
    records: HashMap<FsPath, (EntryMeta, Instant)>,
    freshness: Duration,
}

impl MetaCache {
    pub fn new(freshness: Duration) -> Self {
        Self { records: HashMap::new(), freshness }
    }

    pub fn put(&mut self, path: FsPath, meta: EntryMeta) {
        self.records.insert(path, (meta, Instant::now()));
    }

    /// A record younger than the freshness window.
    pub fn fresh(&self, path: &FsPath) -> Option<&EntryMeta> {
        self.records
            .get(path)
            .filter(|(_, at)| at.elapsed() < self.freshness)
            .map(|(meta, _)| meta)
    }

    /// The last record, however old (`readlink`, log details).
    pub fn latest(&self, path: &FsPath) -> Option<&EntryMeta> {
        self.records.get(path).map(|(meta, _)| meta)
    }

    pub fn invalidate(&mut self, path: &FsPath) {
        self.records.remove(path);
    }

    pub fn invalidate_subtree(&mut self, root: &FsPath) {
        self.records.retain(|path, _| !path.is_same_or_descendant_of(root));
    }
}
```

- [ ] **Step 1b: Inode locks and the mount's own folder (plan "Concurrency model" rules 1, 5)**

`src/locks.rs`:

```rust
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::attr::Ino;

/// Held while one file's write state, uploads or name are being changed.
pub type InodeGuard = OwnedMutexGuard<()>;

/// Forget released locks once the table grows past this many entries.
const PRUNE_ABOVE: usize = 4096;

/// One async lock per inode number (plan "Concurrency model" rule 1). Entries are weak, so
/// a lock nobody holds or waits for costs nothing.
#[derive(Default)]
pub struct InodeLocks {
    locks: Mutex<HashMap<Ino, Weak<AsyncMutex<()>>>>,
}

impl InodeLocks {
    pub async fn lock(&self, ino: Ino) -> InodeGuard {
        self.slot(ino).lock_owned().await
    }

    /// Locks several inodes in ascending inode order, so two renames never deadlock.
    pub async fn lock_all(&self, inos: &[Ino]) -> Vec<InodeGuard> {
        let mut ordered = inos.to_vec();
        ordered.sort_unstable();
        ordered.dedup();
        let mut guards = Vec::with_capacity(ordered.len());
        for ino in ordered {
            guards.push(self.lock(ino).await);
        }
        guards
    }

    fn slot(&self, ino: Ino) -> Arc<AsyncMutex<()>> {
        let mut locks = self.locks.lock().unwrap();
        if let Some(lock) = locks.get(&ino).and_then(Weak::upgrade) {
            return lock;
        }
        if locks.len() > PRUNE_ABOVE {
            locks.retain(|_, lock| lock.strong_count() > 0);
        }
        let lock = Arc::new(AsyncMutex::new(()));
        locks.insert(ino, Arc::downgrade(&lock));
        lock
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn a_second_locker_waits_until_the_first_guard_drops() {
        let locks = Arc::new(InodeLocks::default());
        let first = locks.lock(7).await;
        let waiter = tokio::spawn({
            let locks = locks.clone();
            async move { locks.lock(7).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished());
        drop(first);
        waiter.await.unwrap();
    }

    #[tokio::test]
    async fn lock_all_dedups_and_does_not_deadlock_against_reverse_order() {
        let locks = Arc::new(InodeLocks::default());
        let a = tokio::spawn({
            let locks = locks.clone();
            async move {
                for _ in 0..200 {
                    drop(locks.lock_all(&[3, 9, 3]).await);
                }
            }
        });
        let b = tokio::spawn({
            let locks = locks.clone();
            async move {
                for _ in 0..200 {
                    drop(locks.lock_all(&[9, 3]).await);
                }
            }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            a.await.unwrap();
            b.await.unwrap();
        })
        .await
        .expect("no deadlock");
    }
}
```

`src/workdir.rs`:

```rust
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// Every mount's own folder is `<cache_dir>/mount-<random>`.
pub const MOUNT_DIR_PREFIX: &str = "mount-";
/// Present in every folder a mount created; also the file the mount keeps locked.
pub const MOUNT_DIR_MARKER: &str = ".mindmount-mount";

/// This mount's own folder under the shared cache folder (plan "Concurrency model" rule 5).
/// Holds an exclusive lock on its marker for the mount's lifetime; removes itself on drop.
pub struct MountDir {
    path: PathBuf,
    _lock: File,
}

impl MountDir {
    /// Creates `parent` if needed, removes leftovers of crashed mounts (marked and
    /// unlocked), then creates and locks this mount's folder. Never touches anything else.
    pub fn create(parent: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(parent)?;
        remove_abandoned(parent)?;
        // Build under a name without the prefix, then rename: a sibling's cleanup can never
        // see a marked folder before its marker is locked. The lock survives the rename.
        let id = uuid::Uuid::new_v4().simple().to_string();
        let staging = parent.join(format!(".creating-{id}"));
        std::fs::create_dir(&staging)?;
        let lock = OpenOptions::new().create_new(true).write(true).open(staging.join(MOUNT_DIR_MARKER))?;
        lock.try_lock().map_err(io::Error::other)?;
        let path = parent.join(format!("{MOUNT_DIR_PREFIX}{id}"));
        std::fs::rename(&staging, &path)?;
        Ok(Self { path, _lock: lock })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for MountDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// A sibling is removed only if its name has our prefix, it is a real folder (not a
/// symlink), it carries the marker, and no live mount holds the marker's lock.
fn remove_abandoned(parent: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(parent)? {
        let entry = entry?;
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with(MOUNT_DIR_PREFIX) || !entry.file_type()?.is_dir() {
            continue;
        }
        let Ok(marker) = OpenOptions::new().write(true).open(entry.path().join(MOUNT_DIR_MARKER)) else {
            continue; // no marker: not ours
        };
        if marker.try_lock().is_ok() {
            std::fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}
```

(`File::try_lock` is in the standard library since Rust 1.89; the workspace toolchain is newer.
It is an `flock`-style lock on Linux and macOS, released when the file closes — including when
a mount process crashes.)

`tests/workdir.rs`:

```rust
use std::fs;

use mindmount_mount::workdir::{MOUNT_DIR_MARKER, MountDir};

#[test]
fn two_mounts_share_a_cache_folder_without_touching_each_other() {
    let parent = tempfile::tempdir().unwrap();
    let first = MountDir::create(parent.path()).unwrap();
    fs::write(first.path().join("buffer"), b"unsaved").unwrap();
    let second = MountDir::create(parent.path()).unwrap();
    assert_ne!(first.path(), second.path());
    assert_eq!(fs::read(first.path().join("buffer")).unwrap(), b"unsaved", "the live mount's files survive");
}

#[test]
fn unrelated_files_and_unmarked_folders_survive() {
    let parent = tempfile::tempdir().unwrap();
    fs::write(parent.path().join("notes.txt"), b"keep").unwrap();
    fs::create_dir(parent.path().join("mount-not-ours")).unwrap();
    fs::write(parent.path().join("mount-not-ours/data"), b"keep").unwrap();
    fs::create_dir(parent.path().join("other")).unwrap();
    let _mount = MountDir::create(parent.path()).unwrap();
    assert!(parent.path().join("notes.txt").exists());
    assert!(parent.path().join("mount-not-ours/data").exists());
    assert!(parent.path().join("other").exists());
}

#[test]
fn a_crashed_mounts_marked_unlocked_folder_is_removed() {
    let parent = tempfile::tempdir().unwrap();
    let stale = parent.path().join("mount-crashed");
    fs::create_dir(&stale).unwrap();
    fs::write(stale.join(MOUNT_DIR_MARKER), b"").unwrap(); // marker, but nobody holds its lock
    let _mount = MountDir::create(parent.path()).unwrap();
    assert!(!stale.exists());
}

#[test]
fn a_mount_removes_its_own_folder_when_dropped() {
    let parent = tempfile::tempdir().unwrap();
    let mount = MountDir::create(parent.path()).unwrap();
    let path = mount.path().to_owned();
    drop(mount);
    assert!(!path.exists());
    assert!(parent.path().exists(), "the shared parent is never removed");
}
```

Run: `cargo test -p mindmount-mount --lib locks` and `cargo test -p mindmount-mount --test workdir`
→ PASS (2 + 4 tests).

- [ ] **Step 2: The error log and token expiry**

`src/status.rs` (the status *file* body is completed in Task 10):

```rust
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;

use mindmount_proto::path::FsPath;
use base64::Engine;
use chrono::{DateTime, Utc};

use crate::errno::Errno;

/// The last `capacity` problems, newest last (spec "Status folder").
pub struct ErrorLog {
    lines: Mutex<VecDeque<String>>,
    capacity: usize,
}

impl ErrorLog {
    pub fn new(capacity: usize) -> Self {
        Self { lines: Mutex::new(VecDeque::with_capacity(capacity)), capacity }
    }

    /// One line: time, operation, path, error, detail. The same line goes to stderr.
    pub fn record(&self, op: &str, path: &FsPath, errno: Errno, detail: &str) {
        let line = format!("{} {op} {path} {} {detail}", Utc::now().to_rfc3339(), errno.name());
        tracing::warn!(target: "mindmount_mount", "{line}");
        let mut lines = self.lines.lock().unwrap();
        if lines.len() == self.capacity {
            lines.pop_front();
        }
        lines.push_back(line);
    }

    pub fn render(&self) -> String {
        self.lines.lock().unwrap().iter().map(|line| format!("{line}\n")).collect()
    }
}

/// The `exp` claim of the JWT in `token_file`, unverified (display only).
pub fn token_expiry(token_file: &Path) -> Option<DateTime<Utc>> {
    let token = std::fs::read_to_string(token_file).ok()?;
    let payload = token.trim().split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload).ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    DateTime::from_timestamp(claims.get("exp")?.as_i64()?, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_last_lines_only() {
        let log = ErrorLog::new(2);
        for name in ["a", "b", "c"] {
            log.record("save", &FsPath::parse(&format!("/{name}")).unwrap(), Errno::ESTALE, "x");
        }
        let text = log.render();
        assert!(!text.contains(" /a "));
        assert!(text.contains(" /b ESTALE x"));
        assert!(text.contains(" /c ESTALE x"));
    }

    #[test]
    fn reads_the_token_expiry() {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"exp":2000000000}"#);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("token");
        std::fs::write(&file, format!("h.{payload}.s")).unwrap();
        assert_eq!(token_expiry(&file).unwrap().timestamp(), 2_000_000_000);
    }
}
```

- [ ] **Step 3: Write the failing integration tests**

`tests/common/mod.rs`:

```rust
#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use mindmount_client::{Auth, Client, ClientConfig, RetryPolicy, reqwest};
use mindmount_mount::attr::{Ino, ROOT_INO};
use mindmount_mount::core::MountCore;
use mindmount_mount::errno::Errno;
use mindmount_mount::notify::RecordingNotifier;
use mindmount_mount::remote::RequestCounts;
use mindmount_mount::{Lookup, MountConfig};
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use mindmount_testkit::TestServer;

pub fn p(raw: &str) -> FsPath {
    FsPath::parse(raw).unwrap()
}

/// A server, a `MountCore` over it, and helpers that drive the core the way the kernel
/// would: lookups one name at a time, then open/read/write/flush/release.
pub struct Harness {
    pub server: TestServer,
    pub core: MountCore,
    pub notifier: Arc<RecordingNotifier>,
    _cache: tempfile::TempDir,
}

impl Harness {
    pub async fn new() -> Self {
        Self::build(None, |_| {}).await
    }

    pub async fn with_config(customize: impl FnOnce(&mut MountConfig)) -> Self {
        Self::build(None, customize).await
    }

    pub async fn as_user(principal: &str) -> Self {
        Self::build(Some(principal), |_| {}).await
    }

    pub async fn build(principal: Option<&str>, customize: impl FnOnce(&mut MountConfig)) -> Self {
        Self::over(TestServer::spawn().await, principal, customize)
    }

    /// A second mount over the same server and tenant (two-mount tests).
    pub fn second_mount(&self) -> Harness {
        let server = TestServer { base_url: self.server.base_url.clone(), tenant: self.server.tenant.clone() };
        Self::over(server, None, |_| {})
    }

    fn over(server: TestServer, principal: Option<&str>, customize: impl FnOnce(&mut MountConfig)) -> Self {
        let cache = tempfile::tempdir().unwrap();
        let mut config = MountConfig::new(FsPath::root(), cache.path().join("mount"), 1000, 1000);
        customize(&mut config);
        let client = match principal {
            Some(principal) => server.client_as(principal, &[]),
            None => server.client(),
        };
        let notifier = Arc::new(RecordingNotifier::default());
        let core = MountCore::new(config, client, notifier.clone()).unwrap();
        Self { server, core, notifier, _cache: cache }
    }

    /// Root client for seeding and checking through the API.
    pub fn api(&self) -> Client {
        self.server.client()
    }

    pub async fn put(&self, path: &str, content: impl Into<reqwest::Body>) -> EntryMeta {
        self.api().put(&p(path), content, None).await.unwrap()
    }

    pub async fn server_bytes(&self, path: &str) -> Vec<u8> {
        self.api().read(&p(path)).await.unwrap().to_vec()
    }

    pub fn counts(&self) -> RequestCounts {
        self.core.request_counts()
    }

    /// Mount-relative path → inode, looking up one name at a time like the kernel.
    pub async fn try_ino(&self, path: &str) -> Result<Option<Ino>, Errno> {
        let mut ino = ROOT_INO;
        for name in p(path).segments() {
            match self.core.lookup(ino, name).await? {
                Lookup::Found(entry) => ino = entry.attr.ino,
                Lookup::NotFound { .. } => return Ok(None),
            }
        }
        Ok(Some(ino))
    }

    pub async fn ino(&self, path: &str) -> Ino {
        self.try_ino(path).await.unwrap().unwrap_or_else(|| panic!("{path} not found"))
    }

    pub async fn parent_and_name(&self, path: &str) -> (Ino, String) {
        let path = p(path);
        let parent = self.ino(path.parent().unwrap().as_str()).await;
        (parent, path.name().to_owned())
    }
}

/// A core whose server port refuses connections, with a short timeout and no retries.
pub fn unreachable_core() -> MountCore {
    let config = ClientConfig {
        request_timeout: Duration::from_secs(1),
        connect_timeout: Duration::from_millis(500),
        stall_timeout: Duration::from_secs(1),
        min_upload_bytes_per_sec: 1 << 20,
        retry: RetryPolicy { attempts: 1, delays: vec![] },
    };
    let client = Client::with_config(
        "http://127.0.0.1:9",
        Auth::Open { tenant: "t".into(), principal: None, groups: vec![], scope: None },
        config,
    );
    let cache = std::env::temp_dir().join(format!("mindmount-mount-{}", uuid::Uuid::new_v4()));
    MountCore::new(MountConfig::new(FsPath::root(), cache, 1000, 1000), client, Arc::new(RecordingNotifier::default())).unwrap()
}
```

Add the dev-dependency: `cargo add -p mindmount-mount --dev uuid --features v4`.

`tests/lookup.rs`:

```rust
mod common;

use std::time::Duration;

use mindmount_mount::Lookup;
use mindmount_mount::attr::{ERRORS_FILE_INO, Kind, ROOT_INO, STATUS_DIR_INO};
use mindmount_mount::errno::Errno;
use mindmount_proto::api::PrincipalType;
use common::{Harness, p, unreachable_core};

#[tokio::test]
async fn finds_files_folders_and_links() {
    let h = Harness::new().await;
    h.put("/docs/a.md", "hello").await;
    h.server.link("/l", "/docs").await;

    let docs = h.core.getattr(h.ino("/docs").await).await.unwrap();
    assert_eq!(docs.attr.kind, Kind::Dir);
    let file = h.core.getattr(h.ino("/docs/a.md").await).await.unwrap();
    assert_eq!((file.attr.kind, file.attr.size, file.attr.uid), (Kind::File, 5, 1000));
    assert_eq!(file.ttl, Duration::from_secs(1));
    let link = h.ino("/l").await;
    assert_eq!(h.core.getattr(link).await.unwrap().attr.kind, Kind::Symlink);
    assert_eq!(h.core.readlink(link).await.unwrap(), "docs");
}

#[tokio::test]
async fn metadata_records_are_fresh_for_one_second() {
    let h = Harness::new().await;
    h.put("/a.md", "x").await;
    let ino = h.ino("/a.md").await;
    let before = h.counts();
    h.core.getattr(ino).await.unwrap();
    h.core.lookup(ROOT_INO, "a.md").await.unwrap();
    assert_eq!(h.counts().since(&before).total(), 0, "answered from the record");
    tokio::time::sleep(Duration::from_millis(1100)).await;
    h.core.getattr(ino).await.unwrap();
    assert_eq!(h.counts().since(&before).stat, 1);
}

#[tokio::test]
async fn only_a_real_404_is_cached_as_absence() {
    let h = Harness::new().await;
    assert_eq!(
        h.core.lookup(ROOT_INO, "missing").await.unwrap(),
        Lookup::NotFound { cache_for: Duration::from_secs(1) }
    );
    let unreachable = unreachable_core();
    assert!(matches!(unreachable.lookup(ROOT_INO, "a").await, Err(Errno::EIO | Errno::ETIMEDOUT)));
}

#[tokio::test]
async fn unwritable_entries_show_read_only_modes() {
    let h = Harness::as_user("alice").await;
    h.server.set_acl("/ro", &[(PrincipalType::User, "alice", true, false)]).await;
    h.put("/ro/x.md", "x").await;
    assert_eq!(h.core.getattr(h.ino("/ro").await).await.unwrap().attr.perm, 0o555);
    assert_eq!(h.core.getattr(h.ino("/ro/x.md").await).await.unwrap().attr.perm, 0o444);
}

#[tokio::test]
async fn the_root_option_shows_a_server_subtree() {
    let h = Harness::with_config(|c| c.root = p("/proj")).await;
    h.put("/proj/a.md", "x").await;
    h.put("/outside.md", "x").await;
    assert!(matches!(h.core.lookup(ROOT_INO, "a.md").await.unwrap(), Lookup::Found(_)));
    assert!(matches!(h.core.lookup(ROOT_INO, "outside.md").await.unwrap(), Lookup::NotFound { .. }));
}

#[tokio::test]
async fn the_status_folder_hides_a_server_entry_with_its_name() {
    let h = Harness::new().await;
    h.put("/.mindmount/real.txt", "x").await;
    let Lookup::Found(dir) = h.core.lookup(ROOT_INO, ".mindmount").await.unwrap() else { panic!() };
    assert_eq!(dir.attr.ino, STATUS_DIR_INO);
    let Lookup::Found(errors) = h.core.lookup(STATUS_DIR_INO, "errors").await.unwrap() else { panic!() };
    assert_eq!(errors.attr.ino, ERRORS_FILE_INO);
    assert!(matches!(h.core.lookup(STATUS_DIR_INO, "real.txt").await.unwrap(), Lookup::NotFound { .. }));
}
```

Run: `cargo test -p mindmount-mount --test lookup`
Expected: FAIL to compile (`mindmount_mount::core::MountCore` does not exist).

- [ ] **Step 4: Implement `MountCore` and lookup**

`src/core/mod.rs`:

```rust
mod lookup;

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use mindmount_client::Client;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;

use crate::attr::{Attr, Entry, Ino, Kind, Owner, link_text};
use crate::config::MountConfig;
use crate::errno::{Errno, Op, errno_for, is_not_found};
use crate::inodes::{InodeTable, Origin};
use crate::locks::{InodeGuard, InodeLocks};
use crate::meta::MetaCache;
use crate::names::join_errno;
use crate::notify::KernelNotifier;
use crate::remote::{Remote, RequestCounts};
use crate::status::ErrorLog;
use crate::workdir::MountDir;

/// All behaviour of the mount, without FUSE types. Cheap to clone.
#[derive(Clone)]
pub struct MountCore {
    pub(crate) inner: Arc<Inner>,
}

pub(crate) struct Inner {
    pub config: MountConfig,
    /// This mount's own, locked folder under `config.cache_dir` (Concurrency model rule 5).
    pub work_dir: MountDir,
    pub remote: Remote,
    pub notifier: Arc<dyn KernelNotifier>,
    pub inodes: Mutex<InodeTable>,
    pub meta: Mutex<MetaCache>,
    pub errors: ErrorLog,
    pub next_fh: AtomicU64,
    pub handles: Mutex<HashMap<u64, Handle>>,
    /// Concurrency model rule 1.
    pub locks: InodeLocks,
}

/// An open file handle. Later tasks add `Read` (Task 5) and `Write` (Task 7).
pub(crate) enum Handle {
    /// `/.mindmount/errors` or `/.mindmount/status`: a snapshot rendered at open.
    Virtual(bytes::Bytes),
}

impl MountCore {
    /// Content and write buffers live in this mount's own folder under `config.cache_dir`
    /// (created and locked here, removed when the core is dropped). Nothing else under
    /// `cache_dir` is touched: other mounts may share it (Concurrency model rule 5).
    pub fn new(config: MountConfig, client: Client, notifier: Arc<dyn KernelNotifier>) -> io::Result<Self> {
        let work_dir = MountDir::create(&config.cache_dir)?;
        let inner = Inner {
            work_dir,
            remote: Remote::new(client, config.max_in_flight),
            notifier,
            inodes: Mutex::new(InodeTable::new(config.root.clone())),
            meta: Mutex::new(MetaCache::new(config.metadata_freshness)),
            errors: ErrorLog::new(config.error_log_capacity),
            next_fh: AtomicU64::new(1),
            handles: Mutex::new(HashMap::new()),
            locks: InodeLocks::default(),
            config,
        };
        Ok(Self { inner: Arc::new(inner) })
    }

    /// This mount's own folder (tests check it is the only thing the mount writes to).
    pub fn work_dir(&self) -> &std::path::Path {
        self.inner.work_dir.path()
    }

    // The first callers delete these `expect` attributes: Task 7 the first, Task 9 the second.
    #[expect(dead_code, reason = "first used by the write path (Task 7)")]
    pub(crate) async fn lock_inode(&self, ino: Ino) -> InodeGuard {
        self.inner.locks.lock(ino).await
    }

    #[expect(dead_code, reason = "first used by rename (Task 9)")]
    pub(crate) async fn lock_inodes(&self, inos: &[Ino]) -> Vec<InodeGuard> {
        self.inner.locks.lock_all(inos).await
    }

    pub fn request_counts(&self) -> RequestCounts {
        self.inner.remote.counts()
    }

    pub fn error_log_text(&self) -> String {
        self.inner.errors.render()
    }

    pub(crate) fn owner(&self) -> Owner {
        let c = &self.inner.config;
        Owner { uid: c.uid, gid: c.gid, read_only: c.read_only }
    }

    pub(crate) fn path_of(&self, ino: Ino) -> Result<FsPath, Errno> {
        self.inner.inodes.lock().unwrap().get(ino).map(|i| i.path.clone()).ok_or(Errno::ENOENT)
    }

    pub(crate) fn child_path(&self, parent: Ino, name: &str) -> Result<FsPath, Errno> {
        self.path_of(parent)?.join(name).map_err(join_errno)
    }

    pub(crate) fn entry(&self, attr: Attr) -> Entry {
        Entry { attr, ttl: self.inner.config.attr_ttl }
    }

    pub(crate) fn new_fh(&self) -> u64 {
        self.inner.next_fh.fetch_add(1, Ordering::Relaxed)
    }

    /// Stores a server record and returns its attributes (assigning the inode).
    pub(crate) fn record_meta(&self, path: &FsPath, meta: EntryMeta) -> Attr {
        let ino = self.inner.inodes.lock().unwrap().ino_for(path, Kind::of(&meta));
        let text = meta.link_target.as_ref().map(|target| link_text(path, target, &self.inner.config.root));
        let mut attr = Attr::from_meta(ino, &meta, text.as_deref(), self.owner());
        if let Some(size) = self.size_override(ino) {
            attr.size = size;
        }
        self.inner.meta.lock().unwrap().put(path.clone(), meta);
        attr
    }

    /// A fresh record, or `stat`. `Ok(None)` only for a real `404`.
    pub(crate) async fn fetch_meta(&self, path: &FsPath) -> Result<Option<EntryMeta>, Errno> {
        if let Some(meta) = self.inner.meta.lock().unwrap().fresh(path).cloned() {
            return Ok(Some(meta));
        }
        match self.inner.remote.stat(path).await {
            Ok(meta) => Ok(Some(meta)),
            Err(error) if is_not_found(&error) => {
                self.inner.meta.lock().unwrap().invalidate(path);
                Ok(None)
            }
            Err(error) => Err(self.log_failure("stat", path, errno_for(&error, Op::Lookup), &error.to_string())),
        }
    }

    /// Entries that exist only in this mount (local folders, pending creates).
    pub(crate) fn local_entry(&self, path: &FsPath) -> Option<Entry> {
        let (ino, kind) = {
            let inodes = self.inner.inodes.lock().unwrap();
            let ino = inodes.find(path)?;
            let inode = inodes.get(ino)?;
            if inode.origin == Origin::Server {
                return None;
            }
            (ino, inode.kind)
        };
        let size = self.size_override(ino).unwrap_or(0);
        Some(self.entry(Attr::new(ino, kind, size, SystemTime::now(), true, self.owner())))
    }

    /// The size of a file this mount is writing. Task 7 replaces this body.
    pub(crate) fn size_override(&self, _ino: Ino) -> Option<u64> {
        None
    }

    /// Records failures worth reading later (spec: errors file and log); returns the errno.
    pub(crate) fn log_failure(&self, op: &str, path: &FsPath, errno: Errno, detail: &str) -> Errno {
        if matches!(errno, Errno::EIO | Errno::ETIMEDOUT | Errno::ESTALE | Errno::EACCES) {
            self.inner.errors.record(op, path, errno, detail);
        }
        errno
    }
}
```

`src/core/lookup.rs`:

```rust
use std::time::SystemTime;

use crate::attr::{Attr, ERRORS_FILE_INO, Entry, Ino, Kind, Lookup, ROOT_INO, STATUS_DIR_INO, STATUS_FILE_INO};
use crate::errno::Errno;
use crate::names::STATUS_DIR_NAME;

use super::MountCore;

pub(crate) const ERRORS_FILE_NAME: &str = "errors";
pub(crate) const STATUS_FILE_NAME: &str = "status";

impl MountCore {
    pub async fn lookup(&self, parent: Ino, name: &str) -> Result<Lookup, Errno> {
        if parent == STATUS_DIR_INO {
            return Ok(match self.virtual_entry_by_name(name) {
                Some(entry) => Lookup::Found(entry),
                None => Lookup::NotFound { cache_for: self.inner.config.negative_ttl },
            });
        }
        if parent == ROOT_INO && name == STATUS_DIR_NAME {
            return Ok(Lookup::Found(self.virtual_entry(STATUS_DIR_INO)));
        }
        let path = self.child_path(parent, name)?;
        if let Some(entry) = self.local_entry(&path) {
            return Ok(Lookup::Found(entry));
        }
        match self.fetch_meta(&path).await? {
            Some(meta) => Ok(Lookup::Found(self.entry(self.record_meta(&path, meta)))),
            None => Ok(Lookup::NotFound { cache_for: self.inner.config.negative_ttl }),
        }
    }

    pub async fn getattr(&self, ino: Ino) -> Result<Entry, Errno> {
        if matches!(ino, STATUS_DIR_INO | ERRORS_FILE_INO | STATUS_FILE_INO) {
            return Ok(self.virtual_entry(ino));
        }
        let path = self.path_of(ino)?;
        if let Some(entry) = self.local_entry(&path) {
            return Ok(entry);
        }
        match self.fetch_meta(&path).await? {
            Some(meta) => Ok(self.entry(self.record_meta(&path, meta))),
            // The mount root may not exist yet: it appears once a file is written below it.
            None if ino == ROOT_INO => {
                Ok(self.entry(Attr::new(ROOT_INO, Kind::Dir, 0, SystemTime::now(), true, self.owner())))
            }
            None => Err(Errno::ENOENT),
        }
    }

    pub async fn readlink(&self, ino: Ino) -> Result<String, Errno> {
        let path = self.path_of(ino)?;
        let latest = self.inner.meta.lock().unwrap().latest(&path).cloned();
        let meta = match latest {
            Some(meta) => meta,
            None => self.fetch_meta(&path).await?.ok_or(Errno::ENOENT)?,
        };
        let target = meta.link_target.ok_or(Errno::EINVAL)?;
        Ok(crate::attr::link_text(&path, &target, &self.inner.config.root))
    }

    fn virtual_entry_by_name(&self, name: &str) -> Option<Entry> {
        match name {
            ERRORS_FILE_NAME => Some(self.virtual_entry(ERRORS_FILE_INO)),
            STATUS_FILE_NAME => Some(self.virtual_entry(STATUS_FILE_INO)),
            _ => None,
        }
    }

    /// Virtual entries are read-only; a file's size is its current rendering's length.
    pub(crate) fn virtual_entry(&self, ino: Ino) -> Entry {
        let (kind, size) = match ino {
            STATUS_DIR_INO => (Kind::Dir, 0),
            ERRORS_FILE_INO => (Kind::File, self.inner.errors.render().len() as u64),
            _ => (Kind::File, self.render_status().len() as u64),
        };
        self.entry(Attr::new(ino, kind, size, SystemTime::now(), false, self.owner()))
    }

    /// Replaced by the full status body in Task 10.
    pub(crate) fn render_status(&self) -> String {
        format!("root: {}\n", self.inner.config.root)
    }
}
```

`src/lib.rs`: uncomment the modules and add

```rust
pub use attr::{Attr, Entry, Ino, Kind, Lookup};
pub use core::MountCore;
pub use errno::Errno;
```

- [ ] **Step 5: Run the tests**

Run: `cargo test -p mindmount-mount`
Expected: PASS (unit tests incl. attr, inodes, status, locks; 6 `lookup` tests; 4 `workdir`
tests; 3 `remote` tests).

- [ ] **Step 6: Lint and commit**

```bash
cargo fmt --all && cargo clippy --all-targets -- -D warnings
git add crates/mindmount-mount Cargo.lock
git commit -m "feat(mindmount): mount core with inodes, metadata records and lookup

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 4: Directories — listing, local entries, the status folder

**Files:**
- Create: `src/core/dir.rs`, `tests/dirs.rs`
- Modify: `src/core/mod.rs` (`mod dir;`, `dirs` field), `src/attr.rs` (`DirItem`), `src/lib.rs` (re-export `DirItem`)

**Interfaces:**
- Consumes: `record_meta`, `local_entry`, `virtual_entry`, `InodeTable::local_children`.
- Produces: `pub struct DirItem { pub offset: u64, pub name: String, pub attr: Attr }`;
  `MountCore::opendir(&self, ino) -> Result<u64, Errno>`,
  `MountCore::readdir(&self, fh, offset) -> Result<Vec<DirItem>, Errno>`,
  `MountCore::releasedir(&self, fh)`; crate-private
  `list_server_folder(&self, path: &FsPath) -> Result<Vec<(String, Attr)>, Errno>`
  (Task 11 adds the subtree-snapshot shortcut at its top).

- [ ] **Step 1: Write the failing tests**

`tests/dirs.rs`:

```rust
mod common;

use mindmount_mount::attr::{Kind, ROOT_INO, STATUS_DIR_INO};
use mindmount_proto::api::WriteBatchItem;
use common::{Harness, p};

async fn names(h: &Harness, ino: u64) -> Vec<String> {
    let fh = h.core.opendir(ino).await.unwrap();
    let names = h.core.readdir(fh, 0).unwrap().into_iter().map(|item| item.name).collect();
    h.core.releasedir(fh);
    names
}

#[tokio::test]
async fn lists_every_entry_in_name_order_across_pages() {
    let h = Harness::new().await;
    let items: Vec<WriteBatchItem> = (0..2500)
        .map(|i| WriteBatchItem {
            path: p(&format!("/big/f{i:05}.txt")),
            content: "x".into(),
            media_type: None,
            external_key: None,
            metadata: None,
            if_version: None,
        })
        .collect();
    for chunk in items.chunks(1000) {
        h.api().write_batch(chunk.to_vec()).await.unwrap();
    }
    let big = h.ino("/big").await;
    let before = h.counts();
    let listed = names(&h, big).await;
    assert_eq!(listed.len(), 2502, "2,500 files plus . and ..");
    assert_eq!(&listed[..3], [".", "..", "f00000.txt"]);
    assert_eq!(h.counts().since(&before).list, 3, "one list call per 1,000 entries");

    // READDIRPLUS: the listing filled the records, so lookups of children are free.
    let before = h.counts();
    h.core.lookup(big, "f01234.txt").await.unwrap();
    assert_eq!(h.counts().since(&before).total(), 0);
}

#[tokio::test]
async fn readdir_resumes_from_an_offset() {
    let h = Harness::new().await;
    for name in ["a", "b", "c"] {
        h.put(&format!("/d/{name}"), "x").await;
    }
    let fh = h.core.opendir(h.ino("/d").await).await.unwrap();
    let all = h.core.readdir(fh, 0).unwrap();
    let rest = h.core.readdir(fh, all[2].offset).unwrap();
    assert_eq!(rest.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), ["b", "c"]);
}

#[tokio::test]
async fn links_are_symlinks_and_the_status_folder_is_hidden() {
    let h = Harness::new().await;
    h.put("/docs/a.md", "x").await;
    h.put("/.mindmount/real.txt", "x").await;
    h.server.link("/l", "/docs").await;
    let fh = h.core.opendir(ROOT_INO).await.unwrap();
    let items = h.core.readdir(fh, 0).unwrap();
    let kinds: Vec<(&str, Kind)> = items.iter().map(|i| (i.name.as_str(), i.attr.kind)).collect();
    assert!(kinds.contains(&("l", Kind::Symlink)));
    assert!(kinds.contains(&("docs", Kind::Dir)));
    assert!(!items.iter().any(|i| i.name == ".mindmount"));
}

#[tokio::test]
async fn the_status_folder_lists_its_files() {
    let h = Harness::new().await;
    assert_eq!(names(&h, STATUS_DIR_INO).await, [".", "..", "errors", "status"]);
}

#[tokio::test]
async fn each_opendir_re_lists_so_new_names_appear_at_once() {
    let h = Harness::new().await;
    h.put("/d/a", "x").await;
    let d = h.ino("/d").await;
    assert_eq!(names(&h, d).await.len(), 3);
    h.put("/d/b", "x").await;
    assert_eq!(names(&h, d).await.len(), 4);
}
```

Run: `cargo test -p mindmount-mount --test dirs`
Expected: FAIL to compile (`opendir` missing).

- [ ] **Step 2: Implement**

Add to `src/attr.rs`:

```rust
/// One `readdir` entry. `offset` is the cookie of the *next* entry (FUSE convention).
#[derive(Debug, Clone, PartialEq)]
pub struct DirItem {
    pub offset: u64,
    pub name: String,
    pub attr: Attr,
}
```

Add to `Inner`: `pub dirs: Mutex<HashMap<u64, Vec<DirItem>>>,` (empty in `new`).

`src/core/dir.rs`:

```rust
use std::time::SystemTime;

use mindmount_proto::path::FsPath;

use crate::attr::{Attr, DirItem, ERRORS_FILE_INO, Ino, Kind, ROOT_INO, STATUS_DIR_INO, STATUS_FILE_INO};
use crate::errno::{Errno, Op, errno_for, is_not_found};
use crate::inodes::Origin;
use crate::names::{STATUS_DIR_NAME, join_errno};

use super::MountCore;
use super::lookup::{ERRORS_FILE_NAME, STATUS_FILE_NAME};

impl MountCore {
    /// Lists the folder now (spec: each `opendir` re-lists) and keeps the result for
    /// `readdir`/`readdirplus`, which page through it by offset.
    pub async fn opendir(&self, ino: Ino) -> Result<u64, Errno> {
        let mut entries: Vec<(String, Attr)> = if ino == STATUS_DIR_INO {
            vec![
                (ERRORS_FILE_NAME.to_owned(), self.virtual_entry(ERRORS_FILE_INO).attr),
                (STATUS_FILE_NAME.to_owned(), self.virtual_entry(STATUS_FILE_INO).attr),
            ]
        } else {
            let path = self.path_of(ino)?;
            let local_only = self.inner.inodes.lock().unwrap().get(ino).map(|i| i.origin) == Some(Origin::LocalFolder);
            let mut entries = if local_only { Vec::new() } else { self.list_server_folder(&path).await? };
            if ino == ROOT_INO {
                entries.retain(|(name, _)| name != STATUS_DIR_NAME);
            }
            self.merge_local_children(&path, &mut entries);
            entries
        };
        entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

        let dot = Attr::new(ino, Kind::Dir, 0, SystemTime::now(), true, self.owner());
        let dotdot = Attr { ino: self.parent_ino(ino), ..dot };
        let items = [(".".to_owned(), dot), ("..".to_owned(), dotdot)]
            .into_iter()
            .chain(entries)
            .enumerate()
            .map(|(index, (name, attr))| DirItem { offset: index as u64 + 1, name, attr })
            .collect();
        let fh = self.new_fh();
        self.inner.dirs.lock().unwrap().insert(fh, items);
        Ok(fh)
    }

    pub fn readdir(&self, fh: u64, offset: u64) -> Result<Vec<DirItem>, Errno> {
        let dirs = self.inner.dirs.lock().unwrap();
        let items = dirs.get(&fh).ok_or(Errno::EBADF)?;
        Ok(items.iter().skip(offset as usize).cloned().collect())
    }

    pub fn releasedir(&self, fh: u64) {
        self.inner.dirs.lock().unwrap().remove(&fh);
    }

    /// Every entry of a server folder, page by page, recording metadata (READDIRPLUS).
    pub(crate) async fn list_server_folder(&self, path: &FsPath) -> Result<Vec<(String, Attr)>, Errno> {
        let mut entries = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let page = match self.inner.remote.list_page(path, cursor.as_deref()).await {
                Ok(page) => page,
                // A folder removed remotely lists as empty instead of failing `ls`.
                Err(error) if is_not_found(&error) => return Ok(entries),
                Err(error) => {
                    return Err(self.log_failure("list", path, errno_for(&error, Op::List), &error.to_string()));
                }
            };
            for meta in page.entries {
                let child = path.join(&meta.name).map_err(join_errno)?;
                entries.push((meta.name.clone(), self.record_meta(&child, meta)));
            }
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => return Ok(entries),
            }
        }
    }

    fn merge_local_children(&self, path: &FsPath, entries: &mut Vec<(String, Attr)>) {
        let locals = self.inner.inodes.lock().unwrap().local_children(path);
        for ino in locals {
            let Ok(child) = self.path_of(ino) else { continue };
            if entries.iter().any(|(name, _)| name == child.name()) {
                continue;
            }
            if let Some(entry) = self.local_entry(&child) {
                entries.push((child.name().to_owned(), entry.attr));
            }
        }
    }

    fn parent_ino(&self, ino: Ino) -> Ino {
        if ino == ROOT_INO || ino == STATUS_DIR_INO {
            return ROOT_INO;
        }
        let inodes = self.inner.inodes.lock().unwrap();
        inodes
            .get(ino)
            .and_then(|inode| inode.path.parent())
            .and_then(|parent| inodes.find(&parent))
            .unwrap_or(ROOT_INO)
    }
}
```

`src/lib.rs`: add `DirItem` to the `attr` re-export.

- [ ] **Step 2b: Run**

Run: `cargo test -p mindmount-mount --test dirs`
Expected: PASS (5 tests).

- [ ] **Step 3: Lint and commit**

```bash
cargo fmt --all && cargo clippy --all-targets -- -D warnings
git add crates/mindmount-mount
git commit -m "feat(mindmount): mount directory listing with READDIRPLUS records

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 5: Content cache and small-file reads

**Files:**
- Create: `src/content.rs`, `src/core/read.rs`, `tests/read_small.rs`
- Modify: `src/core/mod.rs` (`mod read;`, `content` and `files` fields, `FileState`,
  `Handle::Read`), `src/lib.rs` (uncomment `content`; re-export `OpenMode`, `Opened`)

**Interfaces:**
- Consumes: `Remote::get_if_changed`, `fetch_meta`, `KernelNotifier::inval_inode`,
  `mindmount_proto::types::parse_etag`.
- Produces:
  - `ContentKey { node_id: Uuid, version: i64, chunk: Option<u64> }` with `ContentKey::whole`,
    `ContentKey::chunk`; `ContentCache::{new, get, insert, insert_from, contains, used_bytes, capacity}`.
  - `pub struct OpenMode { read, write, truncate, append, exclusive: bool }` with
    `OpenMode::from_flags(flags: i32) -> OpenMode` and `OpenMode::read_only()`.
  - `pub struct Opened { pub fh: u64, pub keep_cache: bool, pub direct_io: bool }`.
  - `MountCore::open`, `MountCore::read`, `MountCore::release` (read handles; Task 7 extends
    all three for writes).
  - crate-private `FileState { served_etag, kernel_version, cached }` in `Inner::files`, and
    `MountCore::note_served(ino, key, etag) -> bool` (returns `keep_cache`).

- [ ] **Step 1: The content cache, test first**

`src/content.rs`:

```rust
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Mutex;

use uuid::Uuid;

/// What a cached file holds: a whole version, or one range chunk of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContentKey {
    pub node_id: Uuid,
    pub version: i64,
    pub chunk: Option<u64>,
}

impl ContentKey {
    pub fn whole(node_id: Uuid, version: i64) -> Self {
        Self { node_id, version, chunk: None }
    }

    pub fn chunk(node_id: Uuid, version: i64, index: u64) -> Self {
        Self { node_id, version, chunk: Some(index) }
    }

    fn file_name(&self) -> String {
        match self.chunk {
            None => format!("{}-{}-whole", self.node_id, self.version),
            Some(index) => format!("{}-{}-{index}", self.node_id, self.version),
        }
    }
}

#[derive(Default)]
struct Index {
    entries: HashMap<ContentKey, (u64, u64)>, // (size, last use tick)
    used: u64,
    clock: u64,
}

/// A bounded on-disk LRU of file content keyed by (node id, version[, chunk]). Content for
/// a key never changes, so a hit needs no validation. Evicted files that are still open
/// keep working (unlinked inodes stay readable on Unix).
pub struct ContentCache {
    dir: PathBuf,
    capacity: u64,
    index: Mutex<Index>,
}

impl ContentCache {
    pub fn new(dir: PathBuf, capacity: u64) -> io::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir, capacity, index: Mutex::new(Index::default()) })
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    pub fn used_bytes(&self) -> u64 {
        self.index.lock().unwrap().used
    }

    pub fn contains(&self, key: &ContentKey) -> bool {
        self.index.lock().unwrap().entries.contains_key(key)
    }

    pub fn get(&self, key: &ContentKey) -> Option<File> {
        let mut index = self.index.lock().unwrap();
        index.clock += 1;
        let tick = index.clock;
        let (_, last_use) = index.entries.get_mut(key)?;
        *last_use = tick;
        File::open(self.dir.join(key.file_name())).ok()
    }

    pub fn insert(&self, key: ContentKey, bytes: &[u8]) -> io::Result<File> {
        self.store(key, bytes.len() as u64, |file| file.write_all(bytes))
    }

    /// Copies `len` bytes of `source` from its start (a write buffer after an upload).
    pub fn insert_from(&self, key: ContentKey, source: &File, len: u64) -> io::Result<File> {
        let mut reader = source.try_clone()?;
        reader.seek(SeekFrom::Start(0))?;
        self.store(key, len, |file| io::copy(&mut reader.take(len), file).map(|_| ()))
    }

    fn store(&self, key: ContentKey, size: u64, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<File> {
        let temp = self.dir.join(format!(".tmp-{}", Uuid::new_v4()));
        let mut file = OpenOptions::new().create_new(true).read(true).write(true).open(&temp)?;
        write(&mut file)?;
        file.seek(SeekFrom::Start(0))?;
        if size > self.capacity {
            // Too big to keep: hand out the (unlinked) file without caching it.
            std::fs::remove_file(&temp)?;
            return Ok(file);
        }
        std::fs::rename(&temp, self.dir.join(key.file_name()))?;
        let mut index = self.index.lock().unwrap();
        index.clock += 1;
        let tick = index.clock;
        if let Some((old_size, _)) = index.entries.insert(key, (size, tick)) {
            index.used -= old_size;
        }
        index.used += size;
        self.evict(&mut index, &key);
        Ok(file)
    }

    fn evict(&self, index: &mut Index, keep: &ContentKey) {
        while index.used > self.capacity {
            let Some((&victim, &(size, _))) = index
                .entries
                .iter()
                .filter(|(key, _)| *key != keep)
                .min_by_key(|(_, (_, last_use))| *last_use)
            else {
                return;
            };
            index.entries.remove(&victim);
            index.used -= size;
            let _ = std::fs::remove_file(self.dir.join(victim.file_name()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_all(mut file: File) -> Vec<u8> {
        let mut out = Vec::new();
        file.read_to_end(&mut out).unwrap();
        out
    }

    #[test]
    fn stores_and_returns_content_by_version() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ContentCache::new(dir.path().join("c"), 1024).unwrap();
        let node = Uuid::new_v4();
        cache.insert(ContentKey::whole(node, 1), b"one").unwrap();
        assert_eq!(read_all(cache.get(&ContentKey::whole(node, 1)).unwrap()), b"one");
        assert!(cache.get(&ContentKey::whole(node, 2)).is_none());
    }

    #[test]
    fn evicts_the_least_recently_used_entry() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ContentCache::new(dir.path().join("c"), 10).unwrap();
        let node = Uuid::new_v4();
        cache.insert(ContentKey::chunk(node, 1, 0), b"aaaa").unwrap();
        cache.insert(ContentKey::chunk(node, 1, 1), b"bbbb").unwrap();
        cache.get(&ContentKey::chunk(node, 1, 0)).unwrap(); // 0 is now the most recent
        cache.insert(ContentKey::chunk(node, 1, 2), b"cccc").unwrap();
        assert!(cache.contains(&ContentKey::chunk(node, 1, 0)));
        assert!(!cache.contains(&ContentKey::chunk(node, 1, 1)));
        assert!(cache.used_bytes() <= 10);
    }

    #[test]
    fn an_entry_larger_than_the_cache_is_returned_but_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ContentCache::new(dir.path().join("c"), 2).unwrap();
        let key = ContentKey::whole(Uuid::new_v4(), 1);
        assert_eq!(read_all(cache.insert(key, b"large").unwrap()), b"large");
        assert!(!cache.contains(&key));
        assert_eq!(cache.used_bytes(), 0);
    }
}
```

Run: `cargo test -p mindmount-mount --lib content`
Expected: PASS (3 tests).

- [ ] **Step 2: Write the failing read tests**

Add to `tests/common/mod.rs`:

```rust
use mindmount_mount::OpenMode;

impl Harness {
    /// open(O_RDONLY) + read to EOF in 128 KiB requests (the kernel's usual size) + release.
    pub async fn read_file(&self, path: &str) -> Result<Vec<u8>, Errno> {
        let ino = self.ino(path).await;
        let opened = self.core.open(ino, OpenMode::read_only()).await?;
        let mut out = Vec::new();
        loop {
            let chunk = self.core.read(opened.fh, out.len() as u64, 128 * 1024).await;
            match chunk {
                Ok(bytes) if bytes.is_empty() => break,
                Ok(bytes) => out.extend_from_slice(&bytes),
                Err(errno) => {
                    self.core.release(opened.fh).await;
                    return Err(errno);
                }
            }
        }
        self.core.release(opened.fh).await;
        Ok(out)
    }
}
```

`tests/read_small.rs`:

```rust
mod common;

use std::time::Duration;

use mindmount_mount::OpenMode;
use mindmount_mount::attr::STATUS_FILE_INO;
use common::Harness;

#[tokio::test]
async fn reads_a_small_file() {
    let h = Harness::new().await;
    h.put("/a.txt", "hello world").await;
    assert_eq!(h.read_file("/a.txt").await.unwrap(), b"hello world");
}

#[tokio::test]
async fn a_second_open_within_freshness_sends_no_request_and_keeps_the_page_cache() {
    let h = Harness::new().await;
    h.put("/a.txt", "hello").await;
    h.read_file("/a.txt").await.unwrap();
    let ino = h.ino("/a.txt").await;
    let before = h.counts();
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    assert_eq!(h.counts().since(&before).total(), 0);
    assert!(opened.keep_cache);
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn after_freshness_an_unchanged_file_costs_one_conditional_get() {
    let h = Harness::new().await;
    h.put("/a.txt", "hello").await;
    h.read_file("/a.txt").await.unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let ino = h.ino("/a.txt").await; // lookup refreshes the record (1 stat)
    let before = h.counts();
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    assert_eq!(h.counts().since(&before).total(), 0, "fresh record + cached version");
    assert!(opened.keep_cache);
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn a_remote_change_drops_the_kernel_copy_and_reads_whole_new_content() {
    let h = Harness::new().await;
    h.put("/a.txt", "old").await;
    let ino = h.ino("/a.txt").await;
    h.read_file("/a.txt").await.unwrap();
    h.put("/a.txt", "a much longer new version").await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    assert!(!opened.keep_cache);
    assert!(h.notifier.invalidated_inodes().contains(&ino), "kernel attributes dropped");
    let bytes = h.core.read(opened.fh, 0, 4096).await.unwrap();
    assert_eq!(&bytes[..], b"a much longer new version", "never cut to the old size");
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn status_files_are_read_with_direct_io() {
    let h = Harness::new().await;
    let opened = h.core.open(STATUS_FILE_INO, OpenMode::read_only()).await.unwrap();
    assert!(opened.direct_io);
    let text = h.core.read(opened.fh, 0, 4096).await.unwrap();
    assert!(String::from_utf8_lossy(&text).contains("root: /"));
    h.core.release(opened.fh).await;
}
```

Run: `cargo test -p mindmount-mount --test read_small`
Expected: FAIL to compile (`OpenMode`, `open`, `read`, `release` missing).

- [ ] **Step 3: Implement open/read/release for reading**

Add to `src/attr.rs`:

```rust
/// The parts of `open(2)` flags the mount acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OpenMode {
    pub read: bool,
    pub write: bool,
    pub truncate: bool,
    pub append: bool,
    pub exclusive: bool,
}

impl OpenMode {
    pub fn from_flags(flags: i32) -> Self {
        let access = flags & libc::O_ACCMODE;
        Self {
            read: access == libc::O_RDONLY || access == libc::O_RDWR,
            write: access == libc::O_WRONLY || access == libc::O_RDWR,
            truncate: flags & libc::O_TRUNC != 0,
            append: flags & libc::O_APPEND != 0,
            exclusive: flags & libc::O_EXCL != 0,
        }
    }

    pub fn read_only() -> Self {
        Self { read: true, ..Self::default() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Opened {
    pub fh: u64,
    /// Keep the kernel page cache: the content is the version the kernel already holds.
    pub keep_cache: bool,
    /// Bypass the page cache (virtual files whose size changes between reads).
    pub direct_io: bool,
}
```

with a unit test:

```rust
#[test]
fn open_mode_reads_the_flags() {
    let mode = OpenMode::from_flags(libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND);
    assert!(mode.write && mode.append && !mode.read && !mode.truncate);
    let mode = OpenMode::from_flags(libc::O_RDWR | libc::O_TRUNC | libc::O_EXCL);
    assert!(mode.read && mode.write && mode.truncate && mode.exclusive);
}
```

In `src/core/mod.rs` add:

```rust
use crate::content::{ContentCache, ContentKey};

/// Per-file facts the mount remembers between opens.
#[derive(Default)]
pub(crate) struct FileState {
    /// ETag of the content this mount last served for the file: the base of a later save.
    pub served_etag: Option<String>,
    /// The version whose pages and size the kernel may hold for this inode.
    pub kernel_version: Option<(uuid::Uuid, i64)>,
    /// The whole version cached on disk for this inode, with its ETag (for If-None-Match).
    pub cached: Option<(ContentKey, String)>,
}
```

New `Inner` fields: `pub content: ContentCache` (created in `new`, after the `MountDir`, as
`ContentCache::new(work_dir.path().join("content"), config.cache_capacity_bytes)?` — inside
this mount's own folder, never directly under `config.cache_dir`) and
`pub files: Mutex<HashMap<Ino, FileState>>`. New `Handle` variant:

```rust
    Read { ino: Ino, source: crate::core::read::ReadSource },
```

`src/core/read.rs`:

```rust
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use mindmount_client::Fetched;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, parse_etag};
use bytes::Bytes;
use uuid::Uuid;

use crate::attr::{ERRORS_FILE_INO, Ino, Kind, OpenMode, Opened, STATUS_DIR_INO, STATUS_FILE_INO};
use crate::content::ContentKey;
use crate::errno::{Errno, Op, errno_for};

use super::{Handle, MountCore};

pub(crate) enum ReadSource {
    /// A small file, whole, from the content cache.
    Whole(Arc<std::fs::File>),
    /// A large file read by version-pinned ranges (Task 6).
    Ranged(Arc<RangedFile>),
}

pub(crate) struct RangedFile {
    pub node_id: Uuid,
    pub version: i64,
    pub etag: String,
    pub size: u64,
    /// Where the previous read ended: a read starting here is sequential.
    pub next_sequential: AtomicU64,
}

impl MountCore {
    pub async fn open(&self, ino: Ino, mode: OpenMode) -> Result<Opened, Errno> {
        match ino {
            STATUS_DIR_INO => return Err(Errno::EISDIR),
            ERRORS_FILE_INO | STATUS_FILE_INO => return self.open_virtual(ino, mode),
            _ => {}
        }
        if mode.write || mode.truncate {
            return self.open_for_write(ino, mode).await;
        }
        let path = self.path_of(ino)?;
        let meta = self.meta_for_open(&path).await?;
        match Kind::of(&meta) {
            Kind::Dir => return Err(Errno::EISDIR),
            Kind::Symlink => return Err(Errno::ELOOP),
            Kind::File => {}
        }
        let size = meta.size_bytes.unwrap_or(0).max(0) as u64;
        if size > self.inner.config.whole_file_max_bytes {
            return self.open_ranged(ino, &meta, size);
        }
        self.open_whole(ino, &path, &meta).await
    }

    /// Write opens arrive in Task 7; until then the mount is effectively read-only.
    pub(crate) async fn open_for_write(&self, _ino: Ino, _mode: OpenMode) -> Result<Opened, Errno> {
        Err(Errno::EROFS)
    }

    pub async fn read(&self, fh: u64, offset: u64, size: u32) -> Result<Bytes, Errno> {
        let (ino, source) = {
            let handles = self.inner.handles.lock().unwrap();
            match handles.get(&fh).ok_or(Errno::EBADF)? {
                Handle::Virtual(bytes) => {
                    let start = (offset as usize).min(bytes.len());
                    let end = (start + size as usize).min(bytes.len());
                    return Ok(bytes.slice(start..end));
                }
                Handle::Read { ino, source: ReadSource::Whole(file) } => (*ino, ReadSource::Whole(file.clone())),
                Handle::Read { ino, source: ReadSource::Ranged(file) } => (*ino, ReadSource::Ranged(file.clone())),
            }
        };
        match source {
            ReadSource::Whole(file) => read_at(&file, offset, size),
            ReadSource::Ranged(file) => self.read_ranged(ino, &file, offset, size).await,
        }
    }

    pub async fn release(&self, fh: u64) {
        self.inner.handles.lock().unwrap().remove(&fh);
    }

    fn open_virtual(&self, ino: Ino, mode: OpenMode) -> Result<Opened, Errno> {
        if mode.write || mode.truncate {
            return Err(Errno::EROFS);
        }
        let text = if ino == ERRORS_FILE_INO { self.inner.errors.render() } else { self.render_status() };
        let fh = self.new_fh();
        self.inner.handles.lock().unwrap().insert(fh, Handle::Virtual(Bytes::from(text)));
        Ok(Opened { fh, keep_cache: false, direct_io: true })
    }

    /// The record that decides small vs large and pins ranged reads: fresh, else `stat`.
    /// A stale record could pin a large file to a version that is already gone, making the
    /// first read fail with a false `ESTALE`. (The kernel's own lookup or getattr right
    /// before `open` usually leaves a fresh record, so this rarely costs a request.)
    async fn meta_for_open(&self, path: &FsPath) -> Result<EntryMeta, Errno> {
        self.fetch_meta(path).await?.ok_or(Errno::ENOENT)
    }

    /// Spec "Content": a fresh record whose version is cached opens with no request;
    /// otherwise `GET` with `If-None-Match`.
    async fn open_whole(&self, ino: Ino, path: &FsPath, meta: &EntryMeta) -> Result<Opened, Errno> {
        let fresh = self.inner.meta.lock().unwrap().fresh(path).is_some();
        let recorded = meta.node_id.zip(meta.version).map(|(node, version)| ContentKey::whole(node, version));
        if fresh
            && let (Some(key), Some(etag)) = (recorded, meta.etag.clone())
            && let Some(file) = self.inner.content.get(&key)
        {
            return Ok(self.install_whole(ino, key, etag, file));
        }

        let cached = self.cached_whole(ino);
        let fetched = self
            .inner
            .remote
            .get_if_changed(path, cached.as_ref().map(|(_, etag)| etag.as_str()))
            .await
            .map_err(|error| self.log_failure("read", path, errno_for(&error, Op::Lookup), &error.to_string()))?;
        let (key, etag, file) = match (fetched, cached) {
            (Fetched::NotModified, Some((key, etag))) => match self.inner.content.get(&key) {
                Some(file) => (key, etag, file),
                None => return Box::pin(self.open_whole_uncached(ino, path)).await,
            },
            (Fetched::NotModified, None) => return Box::pin(self.open_whole_uncached(ino, path)).await,
            (Fetched::Content { bytes, etag }, _) => {
                let (node, version) = parse_etag(&etag).ok_or(Errno::EIO)?;
                let key = ContentKey::whole(node, version);
                if Some(key) != recorded {
                    // The record describes another version: re-stat on next getattr.
                    self.inner.meta.lock().unwrap().invalidate(path);
                }
                let file = self.inner.content.insert(key, &bytes).map_err(|_| Errno::EIO)?;
                (key, etag, file)
            }
        };
        Ok(self.install_whole(ino, key, etag, file))
    }

    /// The cached copy vanished between a 304 and the read (evicted): fetch it plainly.
    async fn open_whole_uncached(&self, ino: Ino, path: &FsPath) -> Result<Opened, Errno> {
        self.inner.files.lock().unwrap().entry(ino).or_default().cached = None;
        let meta = self.fetch_meta(path).await?.ok_or(Errno::ENOENT)?;
        self.open_whole(ino, path, &meta).await
    }

    fn cached_whole(&self, ino: Ino) -> Option<(ContentKey, String)> {
        let files = self.inner.files.lock().unwrap();
        files.get(&ino)?.cached.clone().filter(|(key, _)| self.inner.content.contains(key))
    }

    fn install_whole(&self, ino: Ino, key: ContentKey, etag: String, file: std::fs::File) -> Opened {
        let keep_cache = self.note_served(ino, key, &etag);
        self.inner.files.lock().unwrap().entry(ino).or_default().cached = Some((key, etag));
        let fh = self.new_fh();
        self.inner
            .handles
            .lock()
            .unwrap()
            .insert(fh, Handle::Read { ino, source: ReadSource::Whole(Arc::new(file)) });
        Opened { fh, keep_cache, direct_io: false }
    }

    /// Records the version served to the program (the base of a later save) and decides
    /// whether the kernel's copy is still that version. A different version drops the
    /// kernel's attributes (so the size is re-read) and, by not keeping the cache, its pages.
    pub(crate) fn note_served(&self, ino: Ino, key: ContentKey, etag: &str) -> bool {
        let version = (key.node_id, key.version);
        let previous = {
            let mut files = self.inner.files.lock().unwrap();
            let state = files.entry(ino).or_default();
            state.served_etag = Some(etag.to_owned());
            state.kernel_version.replace(version)
        };
        match previous {
            Some(previous) if previous == version => true,
            Some(_) => {
                self.inner.notifier.inval_inode(ino);
                false
            }
            None => false,
        }
    }
}

pub(crate) fn read_at(file: &std::fs::File, offset: u64, size: u32) -> Result<Bytes, Errno> {
    let mut buffer = vec![0u8; size as usize];
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read_at(&mut buffer[filled..], offset + filled as u64) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(Errno::EIO),
        }
    }
    buffer.truncate(filled);
    Ok(Bytes::from(buffer))
}
```

`open_ranged` and `read_ranged` are Task 6; add them now as:

```rust
impl MountCore {
    fn open_ranged(&self, _ino: Ino, _meta: &EntryMeta, _size: u64) -> Result<Opened, Errno> {
        Err(Errno::EFBIG) // Task 6
    }

    async fn read_ranged(&self, _ino: Ino, _file: &RangedFile, _offset: u64, _size: u32) -> Result<Bytes, Errno> {
        Err(Errno::EIO) // Task 6
    }
}
```

Uncomment `pub mod content;` in `lib.rs`, add `pub use attr::{OpenMode, Opened};`.

- [ ] **Step 4: Run**

Run: `cargo test -p mindmount-mount`
Expected: PASS (5 `read_small` tests plus everything earlier).

- [ ] **Step 5: Lint and commit**

```bash
cargo fmt --all && cargo clippy --all-targets -- -D warnings
git add crates/mindmount-mount
git commit -m "feat(mindmount): mount content cache and ETag-validated small-file reads

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 6: Large files — version-pinned ranged reads with read-ahead

**Files:**
- Modify: `src/core/read.rs` (replace the Task 5 stubs of `open_ranged`, `read_ranged`)
- Create: `tests/read_large.rs`

**Interfaces:**
- Consumes: `Remote::read_range`, `ContentCache`, `note_served`, `log_failure`.
- Produces: real `open_ranged`, `read_ranged`, and crate-private
  `fetch_chunk(&self, ino, file: &RangedFile, index: u64) -> Result<Bytes, Errno>`.

- [ ] **Step 1: Write the failing tests**

`tests/read_large.rs` (small thresholds keep the data small: files above 1 MiB are "large",
chunks are 256 KiB):

```rust
mod common;

use std::time::Duration;

use mindmount_mount::OpenMode;
use mindmount_mount::errno::Errno;
use common::Harness;

const MIB: usize = 1024 * 1024;
const CHUNK: u64 = 256 * 1024;

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8 ^ seed).collect()
}

async fn large_harness() -> Harness {
    Harness::with_config(|c| {
        c.whole_file_max_bytes = MIB as u64;
        c.range_chunk_bytes = CHUNK;
    })
    .await
}

#[tokio::test]
async fn opening_a_large_file_fetches_nothing_and_head_reads_one_chunk() {
    let h = large_harness().await;
    let data = pattern(4 * MIB, 0);
    h.put("/big.bin", data.clone()).await;
    let ino = h.ino("/big.bin").await;
    let before = h.counts();
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    assert_eq!(h.counts().since(&before).total(), 0);
    let head = h.core.read(opened.fh, 0, 4096).await.unwrap();
    assert_eq!(&head[..], &data[..4096]);
    assert_eq!(h.counts().since(&before).range, 1);
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn tail_reads_only_the_last_chunk() {
    let h = large_harness().await;
    let data = pattern(4 * MIB, 1);
    h.put("/big.bin", data.clone()).await;
    let ino = h.ino("/big.bin").await;
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    let before = h.counts();
    let offset = data.len() as u64 - 4096;
    let tail = h.core.read(opened.fh, offset, 4096).await.unwrap();
    assert_eq!(&tail[..], &data[data.len() - 4096..]);
    assert_eq!(h.counts().since(&before).range, 1);
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn sequential_reads_fetch_the_next_chunk_ahead() {
    let h = large_harness().await;
    let data = pattern(4 * MIB, 2);
    h.put("/big.bin", data.clone()).await;
    let ino = h.ino("/big.bin").await;
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    h.core.read(opened.fh, 0, CHUNK as u32).await.unwrap();
    h.core.read(opened.fh, CHUNK, CHUNK as u32).await.unwrap(); // sequential: chunk 2 is fetched ahead
    tokio::time::sleep(Duration::from_millis(300)).await;
    let before = h.counts();
    let third = h.core.read(opened.fh, 2 * CHUNK, CHUNK as u32).await.unwrap();
    assert_eq!(&third[..], &data[2 * CHUNK as usize..3 * CHUNK as usize]);
    assert_eq!(h.counts().since(&before).range, 0, "served from read-ahead");
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn a_remote_save_between_chunks_fails_the_read_instead_of_mixing_versions() {
    let h = large_harness().await;
    h.put("/big.bin", pattern(4 * MIB, 3)).await;
    let ino = h.ino("/big.bin").await;
    let opened = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    h.core.read(opened.fh, 0, 4096).await.unwrap();
    h.put("/big.bin", pattern(4 * MIB, 4)).await;
    assert_eq!(h.core.read(opened.fh, 3 * CHUNK, 4096).await, Err(Errno::ESTALE));
    assert!(h.core.error_log_text().contains("ESTALE"));
    h.core.release(opened.fh).await;
    // Re-opening reads the new version.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(h.read_file("/big.bin").await.unwrap(), pattern(4 * MIB, 4));
}
```

Run: `cargo test -p mindmount-mount --test read_large`
Expected: FAIL (`open` returns `EFBIG` from the Task 5 stub).

- [ ] **Step 2: Implement**

Replace the stubs in `src/core/read.rs`:

```rust
use std::sync::atomic::Ordering;

use bytes::BytesMut;

impl MountCore {
    /// Spec "Large files": nothing is fetched on open; the handle is pinned to the version
    /// in the record, and every range sends `If-Match` with its ETag.
    fn open_ranged(&self, ino: Ino, meta: &EntryMeta, size: u64) -> Result<Opened, Errno> {
        let (node_id, version, etag) = match (meta.node_id, meta.version, meta.etag.clone()) {
            (Some(node), Some(version), Some(etag)) => (node, version, etag),
            _ => return Err(Errno::EIO),
        };
        let keep_cache = self.note_served(ino, ContentKey::whole(node_id, version), &etag);
        let file = RangedFile { node_id, version, etag, size, next_sequential: AtomicU64::new(0) };
        let fh = self.new_fh();
        self.inner
            .handles
            .lock()
            .unwrap()
            .insert(fh, Handle::Read { ino, source: ReadSource::Ranged(Arc::new(file)) });
        Ok(Opened { fh, keep_cache, direct_io: false })
    }

    async fn read_ranged(&self, ino: Ino, file: &Arc<RangedFile>, offset: u64, size: u32) -> Result<Bytes, Errno> {
        let end = (offset + u64::from(size)).min(file.size);
        if offset >= end {
            return Ok(Bytes::new());
        }
        let chunk = self.inner.config.range_chunk_bytes;
        let (first, last) = (offset / chunk, (end - 1) / chunk);
        let mut out = BytesMut::with_capacity((end - offset) as usize);
        for index in first..=last {
            let data = self.fetch_chunk(ino, file, index).await?;
            let chunk_start = index * chunk;
            let from = offset.max(chunk_start) - chunk_start;
            let to = (end.min(chunk_start + data.len() as u64) - chunk_start) as usize;
            out.extend_from_slice(&data[from as usize..to]);
        }
        let sequential = offset > 0 && file.next_sequential.load(Ordering::Relaxed) == offset;
        file.next_sequential.store(end, Ordering::Relaxed);
        let next = last + 1;
        if sequential && next * chunk < file.size {
            let (core, file) = (self.clone(), file.clone());
            tokio::spawn(async move {
                let _ = core.fetch_chunk(ino, &file, next).await;
            });
        }
        Ok(out.freeze())
    }

    /// One chunk of the pinned version: from the cache, else a ranged `GET` with `If-Match`.
    /// A `412` means another writer saved a new version since open: `ESTALE`, logged.
    pub(crate) async fn fetch_chunk(&self, ino: Ino, file: &RangedFile, index: u64) -> Result<Bytes, Errno> {
        let key = ContentKey::chunk(file.node_id, file.version, index);
        if let Some(cached) = self.inner.content.get(&key) {
            return read_at(&cached, 0, self.inner.config.range_chunk_bytes as u32);
        }
        let path = self.path_of(ino)?;
        let start = index * self.inner.config.range_chunk_bytes;
        let end = (start + self.inner.config.range_chunk_bytes).min(file.size);
        match self.inner.remote.read_range(&path, start..end, &file.etag).await {
            Ok(bytes) => {
                let _ = self.inner.content.insert(key, &bytes);
                Ok(bytes)
            }
            Err(error) => {
                let errno = errno_for(&error, Op::Read);
                if errno == Errno::ESTALE {
                    self.inner.meta.lock().unwrap().invalidate(&path);
                    let detail = format!("changed since open (opened at {})", file.etag);
                    return Err(self.log_failure("read", &path, errno, &detail));
                }
                Err(self.log_failure("read", &path, errno, &error.to_string()))
            }
        }
    }
}
```

> A read and the read-ahead can fetch the same chunk at once; the cost is at most one extra
> request per chunk, and the cache keeps one copy. Do not add de-duplication.

- [ ] **Step 3: Run**

Run: `cargo test -p mindmount-mount --test read_large`
Expected: PASS (4 tests).

- [ ] **Step 4: Lint and commit**

```bash
cargo fmt --all && cargo clippy --all-targets -- -D warnings
git add crates/mindmount-mount
git commit -m "feat(mindmount): mount reads large files by version-pinned ranges

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 7: Writes — buffers, create, commit on flush, the base ETag, lost saves, truncate

**Files:**
- Create: `src/buffer.rs`, `src/core/write.rs`, `tests/write.rs`, `tests/write_memory.rs`,
  `tests/common/proxy.rs`
- Modify: `src/core/mod.rs` (`mod write;`, `FileState::write`, `Handle::Write`, the real
  `size_override`, `hold_requests`; delete the `#[expect(dead_code)]` on `lock_inode`),
  `src/core/read.rs` (remove the `open_for_write` stub; `open` reads a file's write buffer
  when one exists — `ReadSource::Buffer`; `read` serves `Handle::Write` and
  `ReadSource::Buffer`; `release` delegates write handles), `src/remote.rs` (`Hold`,
  `Remote::hold`; `RequestKind` derives `PartialEq, Eq`), `src/lib.rs` (uncomment `buffer`),
  `tests/common/mod.rs` (`write_file`, `pub mod proxy;`, `Harness::behind_proxy`)

**Interfaces:**
- Consumes: `Remote::{put, stat, get_if_changed, read_range}`, `ContentCache::{get, insert_from}`,
  `check_new_name`, `join_errno`, `note_served`, `InodeTable::{add_local, mark_on_server}`,
  `lock_inode` (Task 3), `parse_etag`.
- Produces:
  - `WriteBuffer::{new, len, write_at, read_at, set_len, read_all, read_prefix, copy_from,
    append_from, drop_front, upload_body}` (`upload_body` returns the body and the SHA-256 of
    what it sends), `BufferMode::{Whole, Append { base_size }}`,
    `PendingUpload { key: Uuid, sent_len: u64 }`, `WriteState` (fields below, including
    `pending: Option<PendingUpload>`).
  - `MountCore::{create, write, flush, fsync, setattr}`; `open_for_write`, `release` for
    write handles; `MountCore::hold_requests(&self, kind: RequestKind) -> Arc<Hold>` (a test
    seam: requests of that kind wait until `Hold::release`; `Hold::entered().await` returns
    once one is waiting). Production code never calls it.
  - `ReadSource::Buffer(Arc<tokio::sync::Mutex<WriteState>>)` (read-your-writes, Concurrency
    model rule 3).
  - crate-private, used by Tasks 8–10 — **the caller holds the file's `InodeLock`**:
    `commit(&self, state: &mut WriteState) -> Result<(), Errno>`; and (any caller)
    `switch_to_whole(&self, state: &mut WriteState) -> Result<(), Errno>`,
    `load_into(&self, path: &FsPath, etag: &str, len: u64, buffer: &mut WriteBuffer) -> Result<(), Errno>`,
    `base_etag_for(&self, ino, current: Option<&str>) -> Option<String>`,
    `check_writable_mount(&self) -> Result<(), Errno>`,
    `check_create_name(&self, parent: &FsPath, name: &str) -> Result<(), Errno>`,
    `write_state(&self, ino) -> Option<Arc<tokio::sync::Mutex<WriteState>>>`,
    `write_handle_state(&self, fh) -> Result<(Ino, Arc<tokio::sync::Mutex<WriteState>>), Errno>`.
  - Test helpers: `Harness::behind_proxy() -> (Harness, Proxy)`; `Proxy` modes `Pass`,
    `Refuse`, `Hang`, `DropResponse` (Task 10 uses the first three).

- [ ] **Step 1: The write buffer**

`src/buffer.rs`:

Add the dependencies: `cargo add -p mindmount-mount sha2 hex`.

```rust
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::Path;

use mindmount_client::reqwest;
use bytes::Bytes;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::attr::Ino;
use crate::config::IN_MEMORY_UPLOAD_MAX_BYTES;

/// Copies between files move at most this much at a time (Concurrency model rule 6).
const COPY_CHUNK_BYTES: usize = 1 << 20;

/// A file being written, held in an unnamed temp file in the mount's storage.
pub struct WriteBuffer {
    file: File,
    len: u64,
}

impl WriteBuffer {
    pub fn new(dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        Ok(Self { file: tempfile::tempfile_in(dir)?, len: 0 })
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn file(&self) -> &File {
        &self.file
    }

    pub fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.file.write_all_at(data, offset)?;
        self.len = self.len.max(offset + data.len() as u64);
        Ok(())
    }

    pub fn read_at(&self, offset: u64, size: u32) -> io::Result<Bytes> {
        let end = (offset + u64::from(size)).min(self.len);
        if offset >= end {
            return Ok(Bytes::new());
        }
        let mut out = vec![0u8; (end - offset) as usize];
        self.file.read_exact_at(&mut out, offset)?;
        Ok(Bytes::from(out))
    }

    pub fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.file.set_len(len)?;
        self.len = len;
        Ok(())
    }

    pub fn read_all(&self) -> io::Result<Bytes> {
        self.read_prefix(self.len)
    }

    /// The first `len` bytes (an append buffer's already-sent part, Concurrency model rule 4).
    pub fn read_prefix(&self, len: u64) -> io::Result<Bytes> {
        self.read_at(0, u32::try_from(len.min(self.len)).map_err(|_| io::Error::other("buffer too large to read whole"))?)
    }

    /// Appends `len` bytes from `reader`, 1 MiB at a time.
    pub fn copy_from(&mut self, reader: &mut impl Read, len: u64) -> io::Result<()> {
        let mut chunk = vec![0u8; COPY_CHUNK_BYTES];
        let mut copied = 0;
        while copied < len {
            let want = (len - copied).min(COPY_CHUNK_BYTES as u64) as usize;
            let read = reader.read(&mut chunk[..want])?;
            if read == 0 {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
            }
            let at = self.len;
            self.write_at(at, &chunk[..read])?;
            copied += read as u64;
        }
        Ok(())
    }

    /// Appends another buffer's content, 1 MiB at a time (turning an append-only buffer into
    /// a whole-file buffer without holding either in memory).
    pub fn append_from(&mut self, other: &WriteBuffer) -> io::Result<()> {
        let mut offset = 0;
        while offset < other.len {
            let chunk = other.read_at(offset, COPY_CHUNK_BYTES as u32)?;
            let at = self.len;
            self.write_at(at, &chunk)?;
            offset += chunk.len() as u64;
        }
        Ok(())
    }

    /// Removes the first `count` bytes (an append buffer after its first `count` bytes were
    /// saved), shifting the rest down 1 MiB at a time.
    pub fn drop_front(&mut self, count: u64) -> io::Result<()> {
        let count = count.min(self.len);
        let remaining = self.len - count;
        let mut moved = 0;
        while moved < remaining {
            let chunk = self.read_at(count + moved, COPY_CHUNK_BYTES as u32)?;
            self.file.write_all_at(&chunk, moved)?;
            moved += chunk.len() as u64;
        }
        self.set_len(remaining)
    }

    /// The upload body and the SHA-256 (lowercase hex) of exactly what it sends. In memory
    /// (so the client can retry it) up to 64 MiB, else streamed from the temp file (sent
    /// once; a failed upload keeps its buffer for the next `flush`/`fsync`).
    pub fn upload_body(&self) -> io::Result<(reqwest::Body, String)> {
        if self.len <= IN_MEMORY_UPLOAD_MAX_BYTES {
            let bytes = self.read_all()?;
            let sha = hex::encode(Sha256::digest(&bytes));
            return Ok((reqwest::Body::from(bytes), sha));
        }
        let sha = self.sha256()?;
        let mut reader = self.file.try_clone()?;
        reader.seek(SeekFrom::Start(0))?;
        let file = tokio::fs::File::from_std(reader);
        let limited = tokio::io::AsyncReadExt::take(file, self.len);
        Ok((reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(limited)), sha))
    }

    fn sha256(&self) -> io::Result<String> {
        let mut hasher = Sha256::new();
        let mut offset = 0;
        while offset < self.len {
            let chunk = self.read_at(offset, COPY_CHUNK_BYTES as u32)?;
            hasher.update(&chunk);
            offset += chunk.len() as u64;
        }
        Ok(hex::encode(hasher.finalize()))
    }
}

/// An upload whose outcome is unknown: the next commit reuses its key (Concurrency model
/// rule 4). `sent_len` is the length that upload sent (an append's bytes, or the whole file).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingUpload {
    pub key: Uuid,
    pub sent_len: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferMode {
    /// The buffer holds the whole file.
    Whole,
    /// `O_APPEND` without reading: the buffer holds only bytes after `base_size`.
    Append { base_size: u64 },
}

/// One file's pending changes, shared by every write handle on it in this mount.
pub struct WriteState {
    pub ino: Ino,
    pub buffer: WriteBuffer,
    pub mode: BufferMode,
    /// Changed since the last upload (a write, a plain create, `O_TRUNC`, a truncate).
    pub dirty: bool,
    /// False for a plain create not uploaded yet (its upload uses `If-None-Match: *`).
    pub on_server: bool,
    /// The condition of the next save (spec "The base ETag").
    pub base_etag: Option<String>,
    pub handles: u32,
    /// A save was rejected (`ESTALE`): the buffer was discarded and every later write or
    /// save on these handles fails until they are closed.
    pub lost: bool,
    /// An upload whose response never arrived; the next commit reuses its key.
    pub pending: Option<PendingUpload>,
}

impl WriteState {
    pub fn size(&self) -> u64 {
        match self.mode {
            BufferMode::Whole => self.buffer.len(),
            BufferMode::Append { base_size } => base_size + self.buffer.len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_past_the_end_grow_the_buffer_and_truncate_shrinks_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut buffer = WriteBuffer::new(dir.path()).unwrap();
        buffer.write_at(0, b"abcd").unwrap();
        buffer.write_at(1, b"XY").unwrap();
        assert_eq!(&buffer.read_all().unwrap()[..], b"aXYd");
        buffer.set_len(2).unwrap();
        assert_eq!(&buffer.read_all().unwrap()[..], b"aX");
    }

    #[test]
    fn append_from_turns_a_suffix_into_the_whole_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut suffix = WriteBuffer::new(dir.path()).unwrap();
        suffix.write_at(0, b"row\n").unwrap();
        let mut whole = WriteBuffer::new(dir.path()).unwrap();
        whole.copy_from(&mut &b"old\n"[..], 4).unwrap();
        whole.append_from(&suffix).unwrap();
        assert_eq!(&whole.read_all().unwrap()[..], b"old\nrow\n");
    }

    #[test]
    fn drop_front_keeps_the_unsent_tail_across_chunk_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let mut buffer = WriteBuffer::new(dir.path()).unwrap();
        let data: Vec<u8> = (0..(3 * COPY_CHUNK_BYTES + 17)).map(|i| (i % 251) as u8).collect();
        buffer.write_at(0, &data).unwrap();
        buffer.drop_front(COPY_CHUNK_BYTES as u64 + 5).unwrap();
        assert_eq!(&buffer.read_all().unwrap()[..], &data[COPY_CHUNK_BYTES + 5..]);
    }

    #[test]
    fn the_upload_hash_matches_the_content() {
        let dir = tempfile::tempdir().unwrap();
        let mut buffer = WriteBuffer::new(dir.path()).unwrap();
        buffer.write_at(0, b"hello").unwrap();
        let (_, sha) = buffer.upload_body().unwrap();
        assert_eq!(sha, "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824");
    }
}
```

Run: `cargo test -p mindmount-mount --lib buffer` → PASS (4 tests).

- [ ] **Step 2: Write the failing write tests**

Add to `tests/common/mod.rs`:

```rust
impl Harness {
    /// Python `open(path, "w").write(data)`: create (or truncate), one write, close.
    pub async fn write_file(&self, path: &str, data: &[u8]) -> Result<(), Errno> {
        let fh = match self.try_ino(path).await? {
            Some(ino) => {
                let mode = OpenMode { write: true, truncate: true, ..OpenMode::default() };
                self.core.open(ino, mode).await?.fh
            }
            None => {
                let (parent, name) = self.parent_and_name(path).await;
                let mode = OpenMode { write: true, ..OpenMode::default() };
                self.core.create(parent, &name, mode).await?.1.fh
            }
        };
        let result = async {
            self.core.write(fh, 0, bytes::Bytes::copy_from_slice(data)).await?;
            self.core.flush(fh).await
        }
        .await;
        self.core.release(fh).await;
        result
    }

    /// A mount whose requests go through a breakable proxy, with 1 s timeouts and no client
    /// retries (so the mount's own retry rules are what the test sees).
    pub async fn behind_proxy() -> (Harness, proxy::Proxy) {
        let server = TestServer::spawn().await;
        let proxy = proxy::Proxy::start(&server.base_url).await;
        let config = ClientConfig {
            request_timeout: Duration::from_secs(1),
            connect_timeout: Duration::from_millis(500),
            stall_timeout: Duration::from_secs(1),
            min_upload_bytes_per_sec: 1 << 20,
            retry: RetryPolicy { attempts: 1, delays: vec![] },
        };
        let client = Client::with_config(proxy.url.clone(), server.open_auth(None, &[]), config);
        let cache = tempfile::tempdir().unwrap();
        let mount_config = MountConfig::new(FsPath::root(), cache.path().join("mount"), 1000, 1000);
        let notifier = Arc::new(RecordingNotifier::default());
        let core = MountCore::new(mount_config, client, notifier.clone()).unwrap();
        (Harness { server, core, notifier, _cache: cache }, proxy)
    }
}
```

Also add `pub mod proxy;` at the top of `tests/common/mod.rs`, and create
`tests/common/proxy.rs` — a TCP forwarder the test can break. The mode is checked on **every
chunk a client sends**, not only when a connection opens, so a pooled keep-alive connection
obeys a mode set after it was opened (a mode checked only at accept time would let a reused
connection slip past `Refuse` or `DropResponse`):

```rust
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Forward to the server.
    Pass,
    /// Close the connection instead of forwarding a request (server down).
    Refuse,
    /// Hold the request forever without forwarding it (server hung).
    Hang,
    /// Forward the request, let the server finish it, then close the connection before any
    /// of the response reaches the client (a lost response).
    DropResponse,
}

pub struct Proxy {
    pub url: String,
    mode: Arc<Mutex<Mode>>,
}

impl Proxy {
    pub async fn start(upstream: &str) -> Proxy {
        let upstream = upstream.trim_start_matches("http://").to_owned();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let mode = Arc::new(Mutex::new(Mode::Pass));
        let shared = mode.clone();
        tokio::spawn(async move {
            loop {
                let Ok((inbound, _)) = listener.accept().await else { return };
                tokio::spawn(serve(inbound, upstream.clone(), shared.clone()));
            }
        });
        Proxy { url, mode }
    }

    pub fn set(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }
}

async fn serve(inbound: TcpStream, upstream: String, mode: Arc<Mutex<Mode>>) {
    let Ok(outbound) = TcpStream::connect(&upstream).await else { return };
    let (mut client_rx, mut client_tx) = inbound.into_split();
    let (mut server_rx, mut server_tx) = outbound.into_split();
    let lose_response = Arc::new(AtomicBool::new(false));
    let lose = lose_response.clone();
    let requests = async move {
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let read = client_rx.read(&mut chunk).await.unwrap_or(0);
            if read == 0 {
                return;
            }
            let current = *mode.lock().unwrap();
            match current {
                Mode::Pass => {}
                Mode::Refuse => return,
                Mode::Hang => std::future::pending::<()>().await,
                Mode::DropResponse => lose.store(true, Ordering::SeqCst),
            }
            if server_tx.write_all(&chunk[..read]).await.is_err() {
                return;
            }
        }
    };
    let responses = async move {
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let read = server_rx.read(&mut chunk).await.unwrap_or(0);
            // The server answered, so it finished the request; the client never hears it.
            if read == 0 || lose_response.load(Ordering::SeqCst) {
                return;
            }
            if client_tx.write_all(&chunk[..read]).await.is_err() {
                return;
            }
        }
    };
    // Either direction ending drops both halves of both connections.
    tokio::select! {
        () = requests => {}
        () = responses => {}
    }
}
```

`tests/write.rs`:

```rust
mod common;

use std::time::Duration;

use mindmount_mount::attr::Kind;
use mindmount_mount::errno::Errno;
use mindmount_mount::remote::RequestKind;
use mindmount_mount::{OpenMode, SetAttr};
use bytes::Bytes;
use common::proxy::Mode;
use common::{Harness, p};

fn write_mode() -> OpenMode {
    OpenMode { write: true, ..OpenMode::default() }
}

#[tokio::test]
async fn a_python_style_write_creates_the_file_with_one_upload() {
    let h = Harness::new().await;
    let before = h.counts();
    h.write_file("/new.txt", b"hello").await.unwrap();
    assert_eq!(h.counts().since(&before).put, 1);
    assert_eq!(h.server_bytes("/new.txt").await, b"hello");
}

#[tokio::test]
async fn shell_redirection_into_a_new_file_uploads_twice() {
    let h = Harness::new().await;
    let (root, name) = h.parent_and_name("/out.txt").await;
    let (_, opened) = h.core.create(root, &name, write_mode()).await.unwrap();
    let before = h.counts();
    h.core.flush(opened.fh).await.unwrap(); // the shell closes the duplicate descriptor
    assert_eq!(h.server_bytes("/out.txt").await, b"", "created empty first");
    h.core.write(opened.fh, 0, Bytes::from_static(b"data")).await.unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.counts().since(&before).put, 2);
    assert_eq!(h.server_bytes("/out.txt").await, b"data");
}

#[tokio::test]
async fn truncating_without_writing_commits_on_flush() {
    let h = Harness::new().await;
    h.put("/f.txt", "content").await;
    let ino = h.ino("/f.txt").await;
    let opened = h.core.open(ino, OpenMode { write: true, truncate: true, ..OpenMode::default() }).await.unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/f.txt").await, b"");
}

#[tokio::test]
async fn touch_creates_an_empty_file_on_close() {
    let h = Harness::new().await;
    let (root, name) = h.parent_and_name("/empty").await;
    let (entry, opened) = h.core.create(root, &name, write_mode()).await.unwrap();
    assert_eq!((entry.attr.kind, entry.attr.size), (Kind::File, 0));
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.api().stat(&p("/empty")).await.unwrap().size_bytes, Some(0));
}

#[tokio::test]
async fn a_partial_overwrite_keeps_the_rest_of_the_file() {
    let h = Harness::new().await;
    h.put("/f.txt", "abcd").await;
    let ino = h.ino("/f.txt").await;
    let opened = h.core.open(ino, write_mode()).await.unwrap();
    h.core.write(opened.fh, 1, Bytes::from_static(b"XY")).await.unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/f.txt").await, b"aXYd");
}

#[tokio::test]
async fn saving_over_a_version_this_mount_did_not_see_is_rejected_and_logged() {
    let h = Harness::new().await;
    h.put("/a.txt", "v1").await;
    assert_eq!(h.read_file("/a.txt").await.unwrap(), b"v1");
    h.put("/a.txt", "v2 from elsewhere").await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(h.write_file("/a.txt", b"my edit of v1").await, Err(Errno::ESTALE));
    assert_eq!(h.server_bytes("/a.txt").await, b"v2 from elsewhere", "nothing overwritten");
    let log = h.core.error_log_text();
    assert!(log.contains("save /a.txt ESTALE"), "{log}");
    assert!(log.contains("base="), "{log}");
}

#[tokio::test]
async fn overwriting_without_reading_is_last_writer_wins() {
    let h = Harness::new().await;
    h.put("/a.txt", "v1").await;
    h.put("/a.txt", "v2").await;
    h.write_file("/a.txt", b"mine").await.unwrap();
    assert_eq!(h.server_bytes("/a.txt").await, b"mine");
}

#[tokio::test]
async fn an_exclusive_create_of_a_taken_name_is_eexist() {
    let h = Harness::new().await;
    let (root, _) = h.parent_and_name("/x").await;
    h.put("/lock", "held").await; // another mount took it after our lookup said "absent"
    let mode = OpenMode { write: true, exclusive: true, ..OpenMode::default() };
    assert_eq!(h.core.create(root, "lock", mode).await.unwrap_err(), Errno::EEXIST);
}

#[tokio::test]
async fn an_exclusive_create_exists_on_the_server_at_once() {
    let h = Harness::new().await;
    let (root, _) = h.parent_and_name("/x").await;
    let mode = OpenMode { write: true, exclusive: true, ..OpenMode::default() };
    let (_, opened) = h.core.create(root, "tmpfile", mode).await.unwrap();
    assert!(h.api().stat(&p("/tmpfile")).await.is_ok());
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn getattr_reports_the_size_being_written() {
    let h = Harness::new().await;
    let (root, name) = h.parent_and_name("/grow.txt").await;
    let (entry, opened) = h.core.create(root, &name, write_mode()).await.unwrap();
    h.core.write(opened.fh, 0, Bytes::from_static(b"0123456789")).await.unwrap();
    assert_eq!(h.core.getattr(entry.attr.ino).await.unwrap().attr.size, 10);
    h.core.release(opened.fh).await;
}

#[tokio::test]
async fn release_never_uploads_and_reports_discarded_changes() {
    let h = Harness::new().await;
    let (root, name) = h.parent_and_name("/never.txt").await;
    let (_, opened) = h.core.create(root, &name, write_mode()).await.unwrap();
    h.core.write(opened.fh, 0, Bytes::from_static(b"x")).await.unwrap();
    h.core.release(opened.fh).await;
    assert!(h.api().stat(&p("/never.txt")).await.is_err());
    assert!(h.core.error_log_text().contains("unsaved changes discarded"));
}

#[tokio::test]
async fn truncate_without_an_open_handle_saves_immediately() {
    let h = Harness::new().await;
    h.put("/t.txt", "hello").await;
    let ino = h.ino("/t.txt").await;
    let entry = h.core.setattr(ino, None, SetAttr { size: Some(2) }).await.unwrap();
    assert_eq!(entry.attr.size, 2);
    assert_eq!(h.server_bytes("/t.txt").await, b"he");
}

#[tokio::test]
async fn a_read_only_mount_refuses_writes_without_a_request() {
    let h = Harness::with_config(|c| c.read_only = true).await;
    h.put("/a.txt", "x").await;
    let ino = h.ino("/a.txt").await;
    let before = h.counts();
    assert_eq!(h.core.open(ino, write_mode()).await.unwrap_err(), Errno::EROFS);
    let (root, _) = h.parent_and_name("/b").await;
    assert_eq!(h.core.create(root, "b", write_mode()).await.unwrap_err(), Errno::EROFS);
    assert_eq!(h.counts().since(&before).total(), 0);
}

#[tokio::test]
async fn rejected_names_are_eperm_without_a_request() {
    let h = Harness::new().await;
    let (root, _) = h.parent_and_name("/x").await;
    let before = h.counts();
    for name in [".notes.md.swp", "4913", "notes.md~"] {
        assert_eq!(h.core.create(root, name, write_mode()).await.unwrap_err(), Errno::EPERM, "{name}");
    }
    assert_eq!(h.counts().since(&before).total(), 0);
}

// Concurrency model rule 3: read your own writes.

#[tokio::test]
async fn a_reader_sees_a_new_files_content_before_it_is_saved() {
    let h = Harness::new().await;
    let (root, name) = h.parent_and_name("/fresh.txt").await;
    let (entry, writer) = h.core.create(root, &name, write_mode()).await.unwrap();
    h.core.write(writer.fh, 0, Bytes::from_static(b"draft")).await.unwrap();
    let before = h.counts();
    let reader = h.core.open(entry.attr.ino, OpenMode::read_only()).await.unwrap();
    assert_eq!(&h.core.read(reader.fh, 0, 100).await.unwrap()[..], b"draft");
    assert_eq!(h.counts().since(&before).total(), 0, "served from this mount's buffer");
    h.core.release(reader.fh).await;
    h.core.flush(writer.fh).await.unwrap();
    h.core.release(writer.fh).await;
}

#[tokio::test]
async fn a_reader_sees_unsaved_changes_to_an_existing_file() {
    let h = Harness::new().await;
    h.put("/f.txt", "server version").await;
    let ino = h.ino("/f.txt").await;
    let writer = h.core.open(ino, write_mode()).await.unwrap();
    h.core.write(writer.fh, 0, Bytes::from_static(b"SERVER")).await.unwrap();
    let reader = h.core.open(ino, OpenMode::read_only()).await.unwrap();
    assert_eq!(&h.core.read(reader.fh, 0, 100).await.unwrap()[..], b"SERVER version");
    h.core.release(reader.fh).await;
    h.core.flush(writer.fh).await.unwrap();
    h.core.release(writer.fh).await;
}

// Concurrency model rule 1: one write state per file, set up under the file's InodeLock.

#[tokio::test]
async fn concurrent_opens_for_write_share_one_buffer() {
    let h = Harness::new().await;
    h.put("/shared.txt", "....").await;
    let ino = h.ino("/shared.txt").await;
    // Hold the first open inside its content load, so the second open arrives meanwhile.
    let hold = h.core.hold_requests(RequestKind::Range);
    let first = tokio::spawn({
        let core = h.core.clone();
        async move { core.open(ino, write_mode()).await }
    });
    hold.entered().await;
    let second = tokio::spawn({
        let core = h.core.clone();
        async move { core.open(ino, write_mode()).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!second.is_finished(), "the second open waits for the first to set up the buffer");
    hold.release();
    let first = first.await.unwrap().unwrap();
    let second = second.await.unwrap().unwrap();
    h.core.write(first.fh, 0, Bytes::from_static(b"ab")).await.unwrap();
    h.core.write(second.fh, 2, Bytes::from_static(b"cd")).await.unwrap();
    h.core.flush(first.fh).await.unwrap();
    h.core.flush(second.fh).await.unwrap();
    h.core.release(first.fh).await;
    h.core.release(second.fh).await;
    assert_eq!(h.server_bytes("/shared.txt").await, b"abcd");
    assert!(!h.core.error_log_text().contains("ESTALE"));
}

// Concurrency model rule 4: a pending upload keeps its key.

#[tokio::test]
async fn a_lost_save_response_retried_without_changes_is_one_replay() {
    let (h, proxy) = Harness::behind_proxy().await;
    h.put("/notes.txt", "v1").await;
    let ino = h.ino("/notes.txt").await;
    let opened = h.core.open(ino, OpenMode { write: true, truncate: true, ..OpenMode::default() }).await.unwrap();
    h.core.write(opened.fh, 0, Bytes::from_static(b"first")).await.unwrap();
    proxy.set(Mode::DropResponse);
    assert_eq!(h.core.flush(opened.fh).await, Err(Errno::EIO), "the response never arrived");
    proxy.set(Mode::Pass);
    let before = h.counts();
    h.core.fsync(opened.fh).await.unwrap();
    assert_eq!(h.counts().since(&before).put, 1, "the server replays the saved result");
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/notes.txt").await, b"first");
    assert!(!h.core.error_log_text().contains("ESTALE"), "no false conflict");
}

#[tokio::test]
async fn a_lost_save_response_followed_by_more_writes_saves_the_newer_content() {
    let (h, proxy) = Harness::behind_proxy().await;
    h.put("/notes.txt", "v1").await;
    let ino = h.ino("/notes.txt").await;
    let opened = h.core.open(ino, OpenMode { write: true, truncate: true, ..OpenMode::default() }).await.unwrap();
    h.core.write(opened.fh, 0, Bytes::from_static(b"first")).await.unwrap();
    proxy.set(Mode::DropResponse);
    assert_eq!(h.core.flush(opened.fh).await, Err(Errno::EIO));
    proxy.set(Mode::Pass);
    assert_eq!(h.server_bytes("/notes.txt").await, b"first", "the lost save was applied");
    h.core.write(opened.fh, 5, Bytes::from_static(b"+more")).await.unwrap();
    let before = h.counts();
    h.core.fsync(opened.fh).await.unwrap();
    assert_eq!(h.counts().since(&before).put, 2, "the replayed result, then the newer content");
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/notes.txt").await, b"first+more");
    assert!(!h.core.error_log_text().contains("ESTALE"), "no false conflict");
}

// Concurrency model rule 6: loading content for a partial write is chunked.

#[tokio::test]
async fn a_partial_write_to_a_large_file_loads_it_in_one_mib_ranges() {
    let h = Harness::new().await;
    let size = 12 * 1024 * 1024 + 5;
    h.put("/big.bin", vec![7u8; size]).await;
    let ino = h.ino("/big.bin").await;
    let before = h.counts();
    let opened = h.core.open(ino, write_mode()).await.unwrap();
    let used = h.counts().since(&before);
    assert_eq!((used.range, used.get), (13, 0), "13 version-pinned 1 MiB ranges, no whole GET");
    h.core.write(opened.fh, 3, Bytes::from_static(b"XY")).await.unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    let saved = h.server_bytes("/big.bin").await;
    assert_eq!(saved.len(), size);
    assert_eq!(&saved[..6], &[7, 7, 7, b'X', b'Y', 7]);
}
```

`tests/write_memory.rs` (its own test binary, because it measures the whole process's heap
with a counting allocator; one test only):

```rust
mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use mindmount_mount::OpenMode;
use bytes::Bytes;
use common::Harness;

struct Counting;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let now = CURRENT.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const FILE_BYTES: usize = 48 * 1024 * 1024;
/// One 1 MiB range at a time plus HTTP and server overhead; loading the whole file would be 48 MiB.
const ALLOWED_GROWTH: usize = 16 * 1024 * 1024;

#[tokio::test]
async fn a_partial_write_to_a_large_file_keeps_memory_bounded() {
    let h = Harness::new().await;
    h.put("/huge.bin", vec![1u8; FILE_BYTES]).await; // freed before measuring
    let ino = h.ino("/huge.bin").await;
    let baseline = CURRENT.load(Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);
    let opened = h.core.open(ino, OpenMode { write: true, ..OpenMode::default() }).await.unwrap();
    h.core.write(opened.fh, 10, Bytes::from_static(b"patch")).await.unwrap();
    let grew = PEAK.load(Ordering::Relaxed).saturating_sub(baseline);
    assert!(grew < ALLOWED_GROWTH, "loading grew the heap by {grew} bytes");
    h.core.release(opened.fh).await;
}
```

Run: `cargo test -p mindmount-mount --test write --test write_memory`
Expected: FAIL to compile (`create`, `write`, `flush`, `SetAttr`, `hold_requests` missing).

- [ ] **Step 3: Implement**

In `src/attr.rs` add:

```rust
/// `setattr` changes the mount acts on; mode, owner and times are accepted and not stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SetAttr {
    pub size: Option<u64>,
}
```

and re-export it from `lib.rs` (`pub use attr::SetAttr;`).

In `src/remote.rs` (the test seam behind `hold_requests`; `RequestKind` gains
`PartialEq, Eq` in its derive):

```rust
/// Holds requests of one kind until released — lets tests pause a request mid-operation to
/// check the Concurrency model's interleavings. Production mounts never create one.
pub struct Hold {
    kind: RequestKind,
    open: tokio::sync::watch::Sender<bool>,
    entered: tokio::sync::Notify,
}

impl Hold {
    /// Returns once a request is waiting at the hold.
    pub async fn entered(&self) {
        self.entered.notified().await;
    }

    /// Lets every held request (and every later one) through.
    pub fn release(&self) {
        let _ = self.open.send(true);
    }
}
```

`Remote` gains a field `hold: Mutex<Option<Arc<Hold>>>` (initialised to `None`), the method

```rust
    pub fn hold(&self, kind: RequestKind) -> Arc<Hold> {
        let (open, _) = tokio::sync::watch::channel(false);
        let hold = Arc::new(Hold { kind, open, entered: tokio::sync::Notify::new() });
        *self.hold.lock().unwrap() = Some(hold.clone());
        hold
    }
```

and, at the start of `call` (before taking a permit, so a held request does not starve the
in-flight limit):

```rust
        let hold = self.hold.lock().unwrap().clone().filter(|hold| hold.kind == kind && !*hold.open.borrow());
        if let Some(hold) = hold {
            let mut open = hold.open.subscribe();
            hold.entered.notify_one();
            let _ = open.wait_for(|open| *open).await;
        }
```

(`use std::sync::Arc;` joins the imports.)

In `src/core/mod.rs`:
- Delete the `#[expect(dead_code, …)]` line above `lock_inode`.
- `FileState` gains `pub write: Option<Arc<tokio::sync::Mutex<crate::buffer::WriteState>>>,`.
- `Handle` gains `Write { ino: Ino, state: Arc<tokio::sync::Mutex<WriteState>>, readable: bool },`.
- Add the test seam:

```rust
    /// Test seam (see `remote::Hold`): requests of `kind` wait until the hold is released.
    pub fn hold_requests(&self, kind: crate::remote::RequestKind) -> Arc<crate::remote::Hold> {
        self.inner.remote.hold(kind)
    }
```

- Replace `size_override`:

```rust
    /// The size of a file this mount is writing. While an upload holds the state's lock the
    /// server's size is reported; the next `getattr` after the upload is exact again.
    pub(crate) fn size_override(&self, ino: Ino) -> Option<u64> {
        let state = self.write_state(ino)?;
        let state = state.try_lock().ok()?;
        Some(state.size())
    }

    pub(crate) fn write_state(&self, ino: Ino) -> Option<Arc<tokio::sync::Mutex<WriteState>>> {
        self.inner.files.lock().unwrap().get(&ino)?.write.clone()
    }

    fn buffers_dir(&self) -> std::path::PathBuf {
        self.inner.work_dir.path().join("buffers")
    }
```

In `src/core/read.rs`:
- delete the `open_for_write` stub;
- `ReadSource` gains the variant
  `Buffer(Arc<tokio::sync::Mutex<crate::buffer::WriteState>>)` — a read-only handle on a file
  this mount is writing (Concurrency model rule 3);
- in `open`, right after the `open_for_write` branch and before `path_of`/`meta_for_open`:

```rust
        // Read your own writes: a pending create or a file open for writing in this mount
        // is read from its buffer, never from the (older or absent) server copy.
        if let Some(state) = self.write_state(ino) {
            let fh = self.new_fh();
            self.inner.handles.lock().unwrap().insert(fh, Handle::Read { ino, source: ReadSource::Buffer(state) });
            return Ok(Opened { fh, keep_cache: false, direct_io: false });
        }
```

- replace `read` (it now serves write handles and buffer readers too, cloning the `Arc`s
  out of the handle table before awaiting):

```rust
    pub async fn read(&self, fh: u64, offset: u64, size: u32) -> Result<Bytes, Errno> {
        enum Source {
            Read(Ino, ReadSource),
            Buffer(Arc<tokio::sync::Mutex<crate::buffer::WriteState>>, bool),
        }
        let source = {
            let handles = self.inner.handles.lock().unwrap();
            match handles.get(&fh).ok_or(Errno::EBADF)? {
                Handle::Virtual(bytes) => {
                    let start = (offset as usize).min(bytes.len());
                    let end = (start + size as usize).min(bytes.len());
                    return Ok(bytes.slice(start..end));
                }
                Handle::Read { source: ReadSource::Buffer(state), .. } => Source::Buffer(state.clone(), true),
                Handle::Read { ino, source: ReadSource::Whole(file) } => Source::Read(*ino, ReadSource::Whole(file.clone())),
                Handle::Read { ino, source: ReadSource::Ranged(file) } => Source::Read(*ino, ReadSource::Ranged(file.clone())),
                Handle::Write { state, readable, .. } => Source::Buffer(state.clone(), *readable),
            }
        };
        match source {
            Source::Buffer(state, readable) => self.read_from_buffer(state, readable, offset, size).await,
            Source::Read(_, ReadSource::Whole(file)) => read_at(&file, offset, size),
            Source::Read(ino, ReadSource::Ranged(file)) => self.read_ranged(ino, &file, offset, size).await,
            Source::Read(_, ReadSource::Buffer(_)) => unreachable!("captured as Source::Buffer above"),
        }
    }
```

- replace `release` with:

```rust
    pub async fn release(&self, fh: u64) {
        let handle = self.inner.handles.lock().unwrap().remove(&fh);
        if let Some(Handle::Write { ino, state, .. }) = handle {
            self.release_write(ino, state).await;
        }
    }
```

`src/core/write.rs`:

```rust
use std::sync::Arc;

use mindmount_client::{ClientError, WriteCondition};
use mindmount_client::reqwest;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, parse_etag};
use bytes::Bytes;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::attr::{Attr, Entry, Ino, Kind, OpenMode, Opened, SetAttr};
use crate::buffer::{BufferMode, PendingUpload, WriteBuffer, WriteState};
use crate::content::ContentKey;
use crate::errno::{Errno, Op, errno_for};
use crate::inodes::Origin;
use crate::names::{NameCheck, check_new_name, join_errno};

use super::{Handle, MountCore};

const DISCARDED_AT_RELEASE: &str = "unsaved changes discarded: the last upload failed and the file was closed";

/// A commit sends at most this many requests: a replay of a lost upload plus the current
/// content (Concurrency model rule 4).
const MAX_UPLOADS_PER_COMMIT: usize = 2;

/// The response never arrived, so the server may or may not have applied the upload: keep
/// its key for the next commit (Concurrency model rule 4).
fn outcome_unknown(error: &ClientError) -> bool {
    match error {
        ClientError::Api { status, .. } => *status >= 500,
        ClientError::Timeout | ClientError::Http(_) => true,
        _ => false,
    }
}

impl MountCore {
    pub(crate) fn check_writable_mount(&self) -> Result<(), Errno> {
        if self.inner.config.read_only { Err(Errno::EROFS) } else { Ok(()) }
    }

    pub(crate) fn check_create_name(&self, parent: &FsPath, name: &str) -> Result<(), Errno> {
        match check_new_name(&self.inner.config.rejected_names, &self.inner.config.root, parent, name) {
            NameCheck::Allowed => Ok(()),
            NameCheck::Rejected | NameCheck::Reserved => Err(Errno::EPERM),
            NameCheck::TooLong => Err(Errno::ENAMETOOLONG),
        }
    }

    /// Spec "The base ETag": the content this mount last served, else the current ETag.
    pub(crate) fn base_etag_for(&self, ino: Ino, current: Option<&str>) -> Option<String> {
        let served = self.inner.files.lock().unwrap().get(&ino).and_then(|s| s.served_etag.clone());
        served.or_else(|| current.map(str::to_owned))
    }

    /// Spec "Creating": a plain create lives in this mount until its first upload; an
    /// exclusive create (`O_EXCL`) asks the server at once, because only the server can
    /// make it exclusive across mounts.
    pub async fn create(&self, parent: Ino, name: &str, mode: OpenMode) -> Result<(Entry, Opened), Errno> {
        self.check_writable_mount()?;
        let parent_path = self.path_of(parent)?;
        self.check_create_name(&parent_path, name)?;
        let path = parent_path.join(name).map_err(join_errno)?;

        // A new inode: nobody else can hold its InodeLock yet, and the kernel serializes
        // creates of one name in one folder.
        let mut state = WriteState {
            ino: 0,
            buffer: WriteBuffer::new(&self.buffers_dir()).map_err(|_| Errno::EIO)?,
            mode: BufferMode::Whole,
            dirty: true,
            on_server: false,
            base_etag: None,
            handles: 1,
            lost: false,
            pending: None,
        };
        let ino = if mode.exclusive {
            let meta = self
                .inner
                .remote
                .put(&path, reqwest::Body::from(Bytes::new()), Some(0), WriteCondition::IfAbsent, Uuid::new_v4())
                .await
                .map_err(|error| self.log_failure("create", &path, errno_for(&error, Op::ExclusiveCreate), &error.to_string()))?;
            state.dirty = false;
            state.on_server = true;
            state.base_etag = meta.etag.clone();
            self.inner.inodes.lock().unwrap().mark_on_server(&path);
            self.record_meta(&path, meta).ino
        } else {
            self.inner.inodes.lock().unwrap().add_local(&path, Kind::File, Origin::PendingCreate)
        };
        state.ino = ino;
        {
            let mut files = self.inner.files.lock().unwrap();
            let file = files.entry(ino).or_default();
            file.served_etag = state.base_etag.clone();
            file.write = Some(Arc::new(AsyncMutex::new(state)));
        }
        let state = self.write_state(ino).expect("just installed");
        let fh = self.new_fh();
        self.inner.handles.lock().unwrap().insert(fh, Handle::Write { ino, state, readable: mode.read });
        let attr = Attr::new(ino, Kind::File, 0, std::time::SystemTime::now(), true, self.owner());
        Ok((self.entry(attr), Opened { fh, keep_cache: false, direct_io: false }))
    }

    /// Spec "Writing": every write handle on a file in this mount shares one buffer. The
    /// InodeLock makes "is there a buffer? if not, load one and install it" one step, so two
    /// opens can never build two buffers (Concurrency model rule 1).
    pub(crate) async fn open_for_write(&self, ino: Ino, mode: OpenMode) -> Result<Opened, Errno> {
        self.check_writable_mount()?;
        let _inode = self.lock_inode(ino).await;
        let state = match self.write_state(ino) {
            Some(state) => {
                let mut guard = state.lock().await;
                guard.handles += 1;
                if mode.truncate {
                    guard.mode = BufferMode::Whole;
                    guard.buffer.set_len(0).map_err(|_| Errno::EIO)?;
                    guard.dirty = true;
                } else if mode.read && matches!(guard.mode, BufferMode::Append { .. }) {
                    self.switch_to_whole(&mut guard).await?;
                }
                drop(guard);
                state
            }
            None => self.new_write_state(ino, mode).await?,
        };
        let fh = self.new_fh();
        self.inner.handles.lock().unwrap().insert(fh, Handle::Write { ino, state, readable: mode.read });
        Ok(Opened { fh, keep_cache: false, direct_io: false })
    }

    async fn new_write_state(&self, ino: Ino, mode: OpenMode) -> Result<Arc<AsyncMutex<WriteState>>, Errno> {
        let path = self.path_of(ino)?;
        let meta = self.fetch_meta(&path).await?.ok_or(Errno::ENOENT)?;
        if Kind::of(&meta) != Kind::File {
            return Err(Errno::EISDIR);
        }
        let base_etag = self.base_etag_for(ino, meta.etag.as_deref());
        let mut state = WriteState {
            ino,
            buffer: WriteBuffer::new(&self.buffers_dir()).map_err(|_| Errno::EIO)?,
            mode: BufferMode::Whole,
            dirty: false,
            on_server: true,
            base_etag,
            handles: 1,
            lost: false,
            pending: None,
        };
        if mode.truncate {
            state.dirty = true;
        } else if mode.append && !mode.read {
            let base_size = meta.size_bytes.unwrap_or(0).max(0) as u64;
            state.mode = BufferMode::Append { base_size };
        } else {
            // Pinned to the version this open saw (`meta`), never the whole file in memory.
            let etag = meta.etag.clone().ok_or(Errno::EIO)?;
            let size = meta.size_bytes.unwrap_or(0).max(0) as u64;
            self.load_into(&path, &etag, size, &mut state.buffer).await?;
        }
        let state = Arc::new(AsyncMutex::new(state));
        self.inner.files.lock().unwrap().entry(ino).or_default().write = Some(state.clone());
        Ok(state)
    }

    /// Fills `buffer` with the first `len` bytes of version `etag`: from the content cache when
    /// that version is cached, else as version-pinned ranges of `range_chunk_bytes` (1 MiB)
    /// written straight to the temp file — memory stays bounded whatever the file size
    /// (Concurrency model rule 6). A version that changed meanwhile fails with `ESTALE`.
    pub(crate) async fn load_into(&self, path: &FsPath, etag: &str, len: u64, buffer: &mut WriteBuffer) -> Result<(), Errno> {
        buffer.set_len(0).map_err(|_| Errno::EIO)?;
        if len == 0 {
            return Ok(());
        }
        if let Some((node, version)) = parse_etag(etag)
            && let Some(mut file) = self.inner.content.get(&ContentKey::whole(node, version))
        {
            return buffer.copy_from(&mut file, len).map_err(|_| Errno::EIO);
        }
        let step = self.inner.config.range_chunk_bytes;
        let mut start = 0;
        while start < len {
            let end = (start + step).min(len);
            let chunk = self
                .inner
                .remote
                .read_range(path, start..end, etag)
                .await
                .map_err(|error| self.log_failure("load", path, errno_for(&error, Op::Read), &error.to_string()))?;
            buffer.write_at(start, &chunk).map_err(|_| Errno::EIO)?;
            start = end;
        }
        Ok(())
    }

    pub async fn write(&self, fh: u64, offset: u64, data: Bytes) -> Result<u32, Errno> {
        let (_, state) = self.write_handle_state(fh)?;
        let mut state = state.lock().await;
        if state.lost {
            return Err(Errno::ESTALE);
        }
        if let BufferMode::Append { base_size } = state.mode {
            let appending = offset == base_size + state.buffer.len();
            if !appending {
                self.switch_to_whole(&mut state).await?;
            }
        }
        let at = match state.mode {
            BufferMode::Whole => offset,
            BufferMode::Append { base_size } => offset - base_size,
        };
        state.buffer.write_at(at, &data).map_err(|_| Errno::EIO)?;
        state.dirty = true;
        Ok(data.len() as u32)
    }

    pub async fn flush(&self, fh: u64) -> Result<(), Errno> {
        match self.write_handle_state(fh) {
            Ok((ino, state)) => {
                let _inode = self.lock_inode(ino).await;
                self.commit(&mut *state.lock().await).await
            }
            Err(_) if self.inner.handles.lock().unwrap().contains_key(&fh) => Ok(()),
            Err(errno) => Err(errno),
        }
    }

    pub async fn fsync(&self, fh: u64) -> Result<(), Errno> {
        self.flush(fh).await
    }

    pub async fn setattr(&self, ino: Ino, _fh: Option<u64>, change: SetAttr) -> Result<Entry, Errno> {
        if let Some(size) = change.size {
            self.check_writable_mount()?;
            let _inode = self.lock_inode(ino).await;
            match self.write_state(ino) {
                Some(state) => {
                    let mut state = state.lock().await;
                    if matches!(state.mode, BufferMode::Append { .. }) {
                        self.switch_to_whole(&mut state).await?;
                    }
                    state.buffer.set_len(size).map_err(|_| Errno::EIO)?;
                    state.dirty = true;
                }
                None => self.truncate_closed_file(ino, size).await?,
            }
        }
        self.getattr(ino).await
    }

    /// `truncate(2)` on a file nobody here has open: load (only the bytes that survive),
    /// cut, conditional save; errors reach the caller. The caller holds the InodeLock.
    async fn truncate_closed_file(&self, ino: Ino, size: u64) -> Result<(), Errno> {
        let path = self.path_of(ino)?;
        let meta = self.fetch_meta(&path).await?.ok_or(Errno::ENOENT)?;
        let mut state = WriteState {
            ino,
            buffer: WriteBuffer::new(&self.buffers_dir()).map_err(|_| Errno::EIO)?,
            mode: BufferMode::Whole,
            dirty: true,
            on_server: true,
            base_etag: self.base_etag_for(ino, meta.etag.as_deref()),
            handles: 0,
            lost: false,
            pending: None,
        };
        let current = meta.size_bytes.unwrap_or(0).max(0) as u64;
        let etag = meta.etag.clone().ok_or(Errno::EIO)?;
        self.load_into(&path, &etag, size.min(current), &mut state.buffer).await?;
        state.buffer.set_len(size).map_err(|_| Errno::EIO)?;
        self.commit(&mut state).await
    }

    /// An append-only buffer becomes a whole-file buffer: old content (pinned to the base
    /// ETag, loaded in 1 MiB ranges) followed by the appended bytes. A changed file means the
    /// appended bytes were based on content that no longer exists: `ESTALE`.
    pub(crate) async fn switch_to_whole(&self, state: &mut WriteState) -> Result<(), Errno> {
        let BufferMode::Append { base_size } = state.mode else { return Ok(()) };
        let path = self.path_of(state.ino)?;
        if state.pending.is_some() {
            // An append whose response was lost may or may not be on the server, so the base
            // version is uncertain. Only a commit (flush/fsync, under the InodeLock) settles it.
            return Err(self.log_failure("append", &path, Errno::EIO, "an earlier append's outcome is unknown; fsync first"));
        }
        let base = state.base_etag.clone().ok_or(Errno::EIO)?;
        let mut whole = WriteBuffer::new(&self.buffers_dir()).map_err(|_| Errno::EIO)?;
        if let Err(errno) = self.load_into(&path, &base, base_size, &mut whole).await {
            if errno == Errno::ESTALE {
                state.lost = true;
            }
            return Err(errno);
        }
        whole.append_from(&state.buffer).map_err(|_| Errno::EIO)?;
        state.buffer = whole;
        state.mode = BufferMode::Whole;
        Ok(())
    }

    /// Uploads a dirty buffer, conditional on the base ETag (spec "When uploads happen").
    /// The caller holds the file's InodeLock (Concurrency model rule 1). An upload whose
    /// response was lost keeps its key in `state.pending`, and the next commit reuses it
    /// (rule 4).
    pub(crate) async fn commit(&self, state: &mut WriteState) -> Result<(), Errno> {
        if state.lost {
            return Err(Errno::ESTALE);
        }
        for _ in 0..MAX_UPLOADS_PER_COMMIT {
            if !state.dirty {
                return Ok(());
            }
            let (path, orphaned) = {
                let inodes = self.inner.inodes.lock().unwrap();
                let inode = inodes.get(state.ino).ok_or(Errno::ENOENT)?;
                (inode.path.clone(), inode.orphaned)
            };
            if orphaned {
                // Unlinked or replaced while open: never recreate it (spec "Writing").
                state.dirty = false;
                state.pending = None;
                return Ok(());
            }
            self.upload_once(state, &path).await?;
        }
        Ok(())
    }

    /// One upload of the buffer (or, for a lost append, of exactly the bytes that append sent).
    async fn upload_once(&self, state: &mut WriteState, path: &FsPath) -> Result<(), Errno> {
        let retrying = state.pending;
        let key = retrying.map_or_else(Uuid::new_v4, |pending| pending.key);
        let (result, sent_len, sent_sha) = match (state.mode, &state.base_etag) {
            (BufferMode::Append { base_size }, Some(base)) if state.on_server => {
                // Appended bytes never change: a retry re-sends exactly what was sent before.
                let sent_len = retrying.map_or(state.buffer.len(), |pending| pending.sent_len);
                let bytes = state.buffer.read_prefix(sent_len).map_err(|_| Errno::EIO)?;
                state.pending = Some(PendingUpload { key, sent_len });
                (self.inner.remote.append(path, bytes, base_size, base, key).await, sent_len, None)
            }
            _ => {
                let condition = match (&state.base_etag, state.on_server) {
                    (_, false) => WriteCondition::IfAbsent,
                    (Some(base), true) => WriteCondition::IfMatch(base.clone()),
                    (None, true) => WriteCondition::None,
                };
                let (body, sha) = state.buffer.upload_body().map_err(|_| Errno::EIO)?;
                let sent_len = state.size();
                state.pending = Some(PendingUpload { key, sent_len });
                (self.inner.remote.put(path, body, Some(sent_len), condition, key).await, sent_len, Some(sha))
            }
        };
        match result {
            Ok(meta) => {
                state.pending = None;
                // A retried whole-file upload may have been answered with the *earlier*
                // attempt's recorded result: then the buffer still needs saving, on top of it.
                let replayed_older = retrying.is_some()
                    && sent_sha.is_some()
                    && meta.content_sha256.as_deref() != sent_sha.as_deref();
                // The buffer is not the replayed version's content: never cache it under
                // that version's key.
                self.after_upload(state, path, meta, sent_len, !replayed_older);
                if replayed_older {
                    state.dirty = true;
                }
                Ok(())
            }
            Err(error) => {
                if !outcome_unknown(&error) {
                    state.pending = None;
                }
                let errno = errno_for(&error, Op::Save);
                if errno == Errno::ESTALE {
                    state.lost = true;
                    state.dirty = false;
                    let detail = self.conflict_detail(path, state.base_etag.as_deref()).await;
                    return Err(self.log_failure("save", path, errno, &detail));
                }
                // Kept dirty: the next flush or fsync tries again (with the same key if the
                // outcome is unknown).
                Err(self.log_failure("save", path, errno, &error.to_string()))
            }
        }
    }

    /// `sent_len`: an append's byte count (those bytes leave the buffer; any written since
    /// stay dirty), or the whole size that was uploaded. `buffer_is_this_version`: false when
    /// the server replayed an older attempt, so the buffer must not be cached as `meta`'s
    /// version.
    fn after_upload(&self, state: &mut WriteState, path: &FsPath, meta: EntryMeta, sent_len: u64, buffer_is_this_version: bool) {
        state.dirty = false;
        state.on_server = true;
        state.base_etag = meta.etag.clone();
        let version = meta.node_id.zip(meta.version);
        match state.mode {
            BufferMode::Append { .. } => {
                let base_size = meta.size_bytes.unwrap_or(0).max(0) as u64;
                state.mode = BufferMode::Append { base_size };
                let _ = state.buffer.drop_front(sent_len);
                state.dirty = !state.buffer.is_empty();
            }
            BufferMode::Whole => {
                if buffer_is_this_version
                    && let (Some((node, version)), Some(etag)) = (version, meta.etag.clone())
                {
                    let key = ContentKey::whole(node, version);
                    if self.inner.content.insert_from(key, state.buffer.file(), state.buffer.len()).is_ok() {
                        self.inner.files.lock().unwrap().entry(state.ino).or_default().cached = Some((key, etag));
                    }
                }
            }
        }
        {
            let mut files = self.inner.files.lock().unwrap();
            let file = files.entry(state.ino).or_default();
            file.served_etag = meta.etag.clone();
            // The kernel's pages already hold what was just written.
            file.kernel_version = version;
        }
        self.inner.inodes.lock().unwrap().mark_on_server(path);
        self.record_meta(path, meta);
    }

    /// For the error log: base and current versions, and who changed the file when.
    async fn conflict_detail(&self, path: &FsPath, base: Option<&str>) -> String {
        let base = base.unwrap_or("none");
        match self.inner.remote.stat(path).await {
            Ok(current) => format!(
                "base={base} current={} by={} at={}",
                current.etag.unwrap_or_default(),
                current.modified_by.unwrap_or_default(),
                current.modified_at.map(|t| t.to_rfc3339()).unwrap_or_default()
            ),
            Err(_) => format!("base={base} current=unknown"),
        }
    }

    pub(crate) async fn read_from_buffer(&self, state: Arc<AsyncMutex<WriteState>>, readable: bool, offset: u64, size: u32) -> Result<Bytes, Errno> {
        if !readable {
            return Err(Errno::EBADF);
        }
        let mut state = state.lock().await;
        if matches!(state.mode, BufferMode::Append { .. }) {
            self.switch_to_whole(&mut state).await?;
        }
        state.buffer.read_at(offset, size).map_err(|_| Errno::EIO)
    }

    /// Under the InodeLock, so an open for write cannot pick up a state that is being dropped
    /// (Concurrency model rule 1).
    async fn release_write(&self, ino: Ino, state: Arc<AsyncMutex<WriteState>>) {
        let _inode = self.lock_inode(ino).await;
        let mut guard = state.lock().await;
        guard.handles = guard.handles.saturating_sub(1);
        if guard.handles > 0 {
            return;
        }
        let (path, origin, orphaned) = match self.inner.inodes.lock().unwrap().get(ino) {
            Some(inode) => (inode.path.clone(), inode.origin, inode.orphaned),
            None => return,
        };
        if guard.dirty && !orphaned {
            // Spec: release never commits; its errors could not reach the program.
            self.inner.errors.record("release", &path, Errno::EIO, DISCARDED_AT_RELEASE);
        }
        drop(guard);
        if let Some(file) = self.inner.files.lock().unwrap().get_mut(&ino) {
            file.write = None;
        }
        if origin == Origin::PendingCreate {
            self.inner.inodes.lock().unwrap().detach(&path);
        }
    }

    pub(crate) fn write_handle_state(&self, fh: u64) -> Result<(Ino, Arc<AsyncMutex<WriteState>>), Errno> {
        match self.inner.handles.lock().unwrap().get(&fh) {
            Some(Handle::Write { ino, state, .. }) => Ok((*ino, state.clone())),
            Some(_) => Err(Errno::EBADF),
            None => Err(Errno::EBADF),
        }
    }
}
```

Note `ErrorLog::record` always records (unlike `log_failure`, which filters): a discarded
buffer is always worth a line.

Check against the Concurrency model before running: every `commit` call in this file is
reached with the file's `InodeLock` held (`flush`, `setattr` → `truncate_closed_file`);
`open_for_write` and `release_write` take it first; nothing waits for an `InodeLock` while
holding a `WriteState` mutex.

- [ ] **Step 4: Run**

Run: `cargo test -p mindmount-mount`
Expected: PASS (20 `write` tests, 1 `write_memory` test, plus everything earlier).

- [ ] **Step 5: Lint and commit**

```bash
cargo fmt --all && cargo clippy --all-targets -- -D warnings
git add crates/mindmount-mount
git commit -m "feat(mindmount): mount writes with commit on flush and base-ETag conflicts

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 8: Append-only handles

**Files:**
- Create: `tests/append.rs`
- Modify: `src/core/write.rs` only if a test exposes a gap (the append paths were written in
  Task 7: `BufferMode::Append`, `switch_to_whole`, the append branch of `commit`)

**Interfaces:**
- Consumes: Task 7's write path (including `WriteState::pending`, Concurrency model rule 4);
  `Remote::append`; `Harness::behind_proxy` and `proxy::Mode` (Task 7).
- Produces: tests that pin the spec's request counts for `>>`.

This task exists so the append behaviour gets its own review surface: the code paths are
in Task 7, and this task proves them against the server and fixes what the tests expose.

- [ ] **Step 1: Write the tests**

`tests/append.rs`:

```rust
mod common;

use std::time::Duration;

use mindmount_mount::OpenMode;
use mindmount_mount::errno::Errno;
use bytes::Bytes;
use common::Harness;
use common::proxy::Mode;

fn append_mode() -> OpenMode {
    OpenMode { write: true, append: true, ..OpenMode::default() }
}

fn csv(rows: usize) -> Vec<u8> {
    (0..rows).flat_map(|i| format!("{i},value-{i}\n").into_bytes()).collect()
}

/// `printf 'row\n' >> big.csv`: the kernel passes offset = current size.
async fn append_line(h: &Harness, path: &str, line: &[u8]) -> Result<(), Errno> {
    let ino = h.ino(path).await;
    let size = h.core.getattr(ino).await?.attr.size;
    let opened = h.core.open(ino, append_mode()).await?;
    let result = async {
        h.core.write(opened.fh, size, Bytes::copy_from_slice(line)).await?;
        h.core.flush(opened.fh).await
    }
    .await;
    h.core.release(opened.fh).await;
    result
}

#[tokio::test]
async fn appending_to_a_large_file_sends_only_the_new_bytes_in_one_request() {
    let h = Harness::new().await;
    let data = csv(200_000); // ~3 MB, blob-stored
    h.put("/big.csv", data.clone()).await;
    let before = h.counts();
    append_line(&h, "/big.csv", b"new,row\n").await.unwrap();
    let used = h.counts().since(&before);
    assert_eq!((used.append, used.get, used.range, used.put), (1, 0, 0, 0));
    let mut expected = data;
    expected.extend_from_slice(b"new,row\n");
    assert_eq!(h.server_bytes("/big.csv").await, expected);
}

#[tokio::test]
async fn two_appends_in_one_open_are_one_request() {
    let h = Harness::new().await;
    h.put("/log.txt", "a\n").await;
    let ino = h.ino("/log.txt").await;
    let opened = h.core.open(ino, append_mode()).await.unwrap();
    h.core.write(opened.fh, 2, Bytes::from_static(b"b\n")).await.unwrap();
    h.core.write(opened.fh, 4, Bytes::from_static(b"c\n")).await.unwrap();
    let before = h.counts();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.counts().since(&before).append, 1);
    assert_eq!(h.server_bytes("/log.txt").await, b"a\nb\nc\n");
}

#[tokio::test]
async fn appends_after_an_fsync_continue_from_the_new_version() {
    let h = Harness::new().await;
    h.put("/log.txt", "a\n").await;
    let ino = h.ino("/log.txt").await;
    let opened = h.core.open(ino, append_mode()).await.unwrap();
    h.core.write(opened.fh, 2, Bytes::from_static(b"b\n")).await.unwrap();
    h.core.fsync(opened.fh).await.unwrap();
    h.core.write(opened.fh, 4, Bytes::from_static(b"c\n")).await.unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/log.txt").await, b"a\nb\nc\n");
}

#[tokio::test]
async fn an_append_to_a_file_changed_elsewhere_is_rejected() {
    let h = Harness::new().await;
    h.put("/log.txt", "a\n").await;
    h.read_file("/log.txt").await.unwrap();
    h.put("/log.txt", "rewritten\n").await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(append_line(&h, "/log.txt", b"b\n").await, Err(Errno::ESTALE));
    assert_eq!(h.server_bytes("/log.txt").await, b"rewritten\n");
}

#[tokio::test]
async fn appending_to_a_new_file_creates_it() {
    let h = Harness::new().await;
    let (root, name) = h.parent_and_name("/new.log").await;
    let (_, opened) = h.core.create(root, &name, append_mode()).await.unwrap();
    h.core.write(opened.fh, 0, Bytes::from_static(b"first\n")).await.unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/new.log").await, b"first\n");
}

#[tokio::test]
async fn reading_through_an_append_handle_switches_to_the_whole_file() {
    let h = Harness::new().await;
    h.put("/log.txt", "a\n").await;
    let ino = h.ino("/log.txt").await;
    let mode = OpenMode { read: true, write: true, append: true, ..OpenMode::default() };
    let opened = h.core.open(ino, mode).await.unwrap();
    h.core.write(opened.fh, 2, Bytes::from_static(b"b\n")).await.unwrap();
    assert_eq!(&h.core.read(opened.fh, 0, 100).await.unwrap()[..], b"a\nb\n");
    let before = h.counts();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.counts().since(&before).put, 1, "a whole-file save after switching");
    assert_eq!(h.server_bytes("/log.txt").await, b"a\nb\n");
}

/// Concurrency model rule 4: the lost append is re-sent with its key and exactly its bytes
/// (the server replays it), then the bytes written since go up with a new key.
#[tokio::test]
async fn a_lost_append_response_is_replayed_once_and_later_bytes_follow() {
    let (h, proxy) = Harness::behind_proxy().await;
    h.put("/log.txt", "a\n").await;
    let ino = h.ino("/log.txt").await;
    let opened = h.core.open(ino, append_mode()).await.unwrap();
    h.core.write(opened.fh, 2, Bytes::from_static(b"b\n")).await.unwrap();
    proxy.set(Mode::DropResponse);
    assert_eq!(h.core.flush(opened.fh).await, Err(Errno::EIO));
    proxy.set(Mode::Pass);
    h.core.write(opened.fh, 4, Bytes::from_static(b"c\n")).await.unwrap();
    let before = h.counts();
    h.core.fsync(opened.fh).await.unwrap();
    assert_eq!(h.counts().since(&before).append, 2, "the replay, then the new bytes");
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/log.txt").await, b"a\nb\nc\n", "b\\n is on the server exactly once");
    assert!(!h.core.error_log_text().contains("ESTALE"));
}
```

- [ ] **Step 2: Run, and fix what fails**

Run: `cargo test -p mindmount-mount --test append`
Expected: PASS (7 tests). Note: `RDWR|APPEND` opens load the whole content in
`new_write_state` (`mode.read` is set), so the last test's read needs no switch; the write
at offset 2 is then a whole-buffer write.

- [ ] **Step 3: Lint and commit**

```bash
cargo fmt --all && cargo clippy --all-targets -- -D warnings
git add crates/mindmount-mount
git commit -m "test(mindmount): mount appends send only the new bytes

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 9: Namespace — rename, unlink, local folders, rmdir

**Files:**
- Create: `src/core/namespace.rs`, `tests/namespace.rs`
- Modify: `src/core/mod.rs` (`mod namespace;`, `invalidate_ancestors` helper; delete the
  `#[expect(dead_code, …)]` line above `lock_inodes`)

**Interfaces:**
- Consumes: `Remote::{move_path, delete, list_page}`, `commit`, `base_etag_for`,
  `check_create_name`, `check_writable_mount`, `InodeTable::{rename, detach, add_local,
  remove_local, has_local_descendants}`, `lock_inode`, `lock_inodes`, `hold_requests`
  (Concurrency model rules 1–2: `rename` locks source and target, `unlink` its file, before
  reading their state).
- Produces: `MountCore::{rename, unlink, mkdir, rmdir}`; crate-private
  `invalidate_ancestors(&self, path: &FsPath)`.

- [ ] **Step 1: Write the failing tests**

`tests/namespace.rs`:

```rust
mod common;

use std::time::Duration;

use mindmount_mount::attr::ROOT_INO;
use mindmount_mount::errno::Errno;
use mindmount_mount::remote::RequestKind;
use mindmount_mount::{Lookup, OpenMode};
use bytes::Bytes;
use common::{Harness, p};

fn write_mode() -> OpenMode {
    OpenMode { write: true, ..OpenMode::default() }
}

/// Editor-style save: write a temp file next to the target, then rename it over the target.
async fn editor_save(h: &Harness, path: &str, content: &[u8]) -> Result<(), Errno> {
    let tmp = format!("{path}.tmp");
    h.write_file(&tmp, content).await?;
    let (parent, tmp_name) = h.parent_and_name(&tmp).await;
    let name = p(path).name().to_owned();
    h.core.rename(parent, &tmp_name, parent, &name, false).await
}

#[tokio::test]
async fn an_editor_save_is_one_upload_and_one_move() {
    let h = Harness::new().await;
    h.put("/doc.md", "v1").await;
    assert_eq!(h.read_file("/doc.md").await.unwrap(), b"v1");
    let before = h.counts();
    editor_save(&h, "/doc.md", b"v2").await.unwrap();
    let used = h.counts().since(&before);
    assert_eq!((used.put, used.moves), (1, 1));
    assert!(used.total() <= 5, "spec: an editor-style save costs at most 5 requests ({used:?})");
    assert_eq!(h.server_bytes("/doc.md").await, b"v2");
    assert!(h.api().stat(&p("/doc.md.tmp")).await.is_err());
}

#[tokio::test]
async fn replacing_a_target_changed_elsewhere_is_rejected() {
    let h = Harness::new().await;
    h.put("/doc.md", "v1").await;
    h.read_file("/doc.md").await.unwrap();
    h.put("/doc.md", "v2 from elsewhere").await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(editor_save(&h, "/doc.md", b"my edit").await, Err(Errno::ESTALE));
    assert_eq!(h.server_bytes("/doc.md").await, b"v2 from elsewhere");
    assert!(h.core.error_log_text().contains("rename /doc.md ESTALE"));
}

#[tokio::test]
async fn a_no_replace_rename_onto_an_existing_name_is_eexist() {
    let h = Harness::new().await;
    h.put("/a", "a").await;
    h.put("/b", "b").await;
    h.ino("/a").await;
    assert_eq!(h.core.rename(ROOT_INO, "a", ROOT_INO, "b", true).await, Err(Errno::EEXIST));
}

#[tokio::test]
async fn a_folder_rename_moves_the_subtree_and_open_files_follow() {
    let h = Harness::new().await;
    h.put("/d/a.txt", "old").await;
    let ino = h.ino("/d/a.txt").await;
    let opened = h.core.open(ino, OpenMode { write: true, truncate: true, ..OpenMode::default() }).await.unwrap();
    h.core.write(opened.fh, 0, Bytes::from_static(b"new")).await.unwrap();
    h.core.rename(ROOT_INO, "d", ROOT_INO, "e", false).await.unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/e/a.txt").await, b"new");
    assert!(h.api().stat(&p("/d/a.txt")).await.is_err());
}

#[tokio::test]
async fn unlinking_an_open_file_never_recreates_it() {
    let h = Harness::new().await;
    h.put("/f.txt", "x").await;
    let ino = h.ino("/f.txt").await;
    let opened = h.core.open(ino, write_mode()).await.unwrap();
    h.core.write(opened.fh, 0, Bytes::from_static(b"y")).await.unwrap();
    h.core.unlink(ROOT_INO, "f.txt").await.unwrap();
    assert_eq!(h.core.read(opened.fh, 0, 1).await, Err(Errno::EBADF), "a write-only handle");
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    assert!(h.api().stat(&p("/f.txt")).await.is_err());
}

#[tokio::test]
async fn replacing_an_open_file_orphans_it() {
    let h = Harness::new().await;
    h.put("/target.txt", "old").await;
    let target = h.ino("/target.txt").await;
    let opened = h.core.open(target, write_mode()).await.unwrap();
    h.core.write(opened.fh, 0, Bytes::from_static(b"stale handle")).await.unwrap();
    editor_save(&h, "/target.txt", b"replacement").await.unwrap();
    h.core.flush(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/target.txt").await, b"replacement");
}

#[tokio::test]
async fn unlinking_a_file_changed_elsewhere_is_rejected() {
    let h = Harness::new().await;
    h.put("/f.txt", "v1").await;
    h.read_file("/f.txt").await.unwrap();
    h.put("/f.txt", "v2").await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    h.ino("/f.txt").await;
    assert_eq!(h.core.unlink(ROOT_INO, "f.txt").await, Err(Errno::ESTALE));
    assert_eq!(h.server_bytes("/f.txt").await, b"v2");
}

#[tokio::test]
async fn mkdir_is_local_until_a_file_lands_inside() {
    let h = Harness::new().await;
    let other = h.second_mount();
    let before = h.counts();
    let out = h.core.mkdir(ROOT_INO, "out").await.unwrap();
    assert_eq!(h.counts().since(&before).total(), 1, "one stat to check the name is free");
    assert!(matches!(h.core.lookup(ROOT_INO, "out").await.unwrap(), Lookup::Found(_)));
    assert!(matches!(other.core.lookup(ROOT_INO, "out").await.unwrap(), Lookup::NotFound { .. }));
    h.write_file("/out/a.txt", b"x").await.unwrap();
    assert!(matches!(other.core.lookup(ROOT_INO, "out").await.unwrap(), Lookup::Found(_)));
    assert_eq!(h.core.getattr(out.attr.ino).await.unwrap().attr.ino, out.attr.ino);
}

#[tokio::test]
async fn rmdir_follows_the_folder_rules() {
    let h = Harness::new().await;
    // A local empty folder is simply forgotten.
    h.core.mkdir(ROOT_INO, "empty").await.unwrap();
    h.core.rmdir(ROOT_INO, "empty").await.unwrap();
    assert!(matches!(h.core.lookup(ROOT_INO, "empty").await.unwrap(), Lookup::NotFound { .. }));
    // A server folder with files.
    h.put("/full/a", "x").await;
    h.ino("/full").await;
    assert_eq!(h.core.rmdir(ROOT_INO, "full").await, Err(Errno::ENOTEMPTY));
    // `rm -r`: once the last file is gone, the implicit folder is gone and rmdir succeeds.
    let full = h.ino("/full").await;
    h.core.unlink(full, "a").await.unwrap();
    h.core.rmdir(ROOT_INO, "full").await.unwrap();
    // An empty anchor is managed through the API.
    h.server.anchor("/anchor").await;
    h.ino("/anchor").await;
    assert_eq!(h.core.rmdir(ROOT_INO, "anchor").await, Err(Errno::EPERM));
}

#[tokio::test]
async fn renaming_onto_a_rejected_name_is_eperm() {
    let h = Harness::new().await;
    h.put("/notes.md", "x").await;
    h.ino("/notes.md").await;
    assert_eq!(h.core.rename(ROOT_INO, "notes.md", ROOT_INO, "notes.md~", false).await, Err(Errno::EPERM));
    assert_eq!(h.core.mkdir(ROOT_INO, "node_modules").await.unwrap_err(), Errno::EPERM);
}

#[tokio::test]
async fn a_read_only_mount_refuses_namespace_changes() {
    let h = Harness::with_config(|c| c.read_only = true).await;
    h.put("/a", "x").await;
    h.ino("/a").await;
    assert_eq!(h.core.unlink(ROOT_INO, "a").await, Err(Errno::EROFS));
    assert_eq!(h.core.rename(ROOT_INO, "a", ROOT_INO, "b", false).await, Err(Errno::EROFS));
    assert_eq!(h.core.mkdir(ROOT_INO, "d").await.unwrap_err(), Errno::EROFS);
}

// Concurrency model rule 1: name changes wait for an upload of the same file.

#[tokio::test]
async fn a_rename_waits_for_an_upload_in_flight_and_the_file_ends_up_at_the_new_name() {
    let h = Harness::new().await;
    h.put("/draft.txt", "v1").await;
    let ino = h.ino("/draft.txt").await;
    let opened = h.core.open(ino, OpenMode { write: true, truncate: true, ..OpenMode::default() }).await.unwrap();
    h.core.write(opened.fh, 0, Bytes::from_static(b"v2")).await.unwrap();
    let hold = h.core.hold_requests(RequestKind::Put);
    let flush = tokio::spawn({
        let core = h.core.clone();
        let fh = opened.fh;
        async move { core.flush(fh).await }
    });
    hold.entered().await; // the upload has read the old path and is on the wire
    let rename = tokio::spawn({
        let core = h.core.clone();
        async move { core.rename(ROOT_INO, "draft.txt", ROOT_INO, "final.txt", false).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!rename.is_finished(), "the rename waits for the upload's InodeLock");
    hold.release();
    flush.await.unwrap().unwrap();
    rename.await.unwrap().unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/final.txt").await, b"v2");
    assert!(h.api().stat(&p("/draft.txt")).await.is_err(), "nothing left at the old name");
}

#[tokio::test]
async fn a_folder_rename_waits_for_an_upload_inside_it() {
    let h = Harness::new().await;
    h.put("/d/a.txt", "old").await;
    let ino = h.ino("/d/a.txt").await;
    let opened = h.core.open(ino, OpenMode { write: true, truncate: true, ..OpenMode::default() }).await.unwrap();
    h.core.write(opened.fh, 0, Bytes::from_static(b"new")).await.unwrap();
    let hold = h.core.hold_requests(RequestKind::Put);
    let flush = tokio::spawn({
        let core = h.core.clone();
        let fh = opened.fh;
        async move { core.flush(fh).await }
    });
    hold.entered().await;
    let rename = tokio::spawn({
        let core = h.core.clone();
        async move { core.rename(ROOT_INO, "d", ROOT_INO, "e", false).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!rename.is_finished(), "the folder rename waits for the upload below it");
    hold.release();
    flush.await.unwrap().unwrap();
    rename.await.unwrap().unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/e/a.txt").await, b"new");
    assert!(h.api().stat(&p("/d/a.txt")).await.is_err());
}

#[tokio::test]
async fn an_unlink_during_a_new_files_first_upload_leaves_nothing_on_the_server() {
    let h = Harness::new().await;
    let (root, _) = h.parent_and_name("/x").await;
    let (_, opened) = h.core.create(root, "temp.txt", write_mode()).await.unwrap();
    h.core.write(opened.fh, 0, Bytes::from_static(b"scratch")).await.unwrap();
    let hold = h.core.hold_requests(RequestKind::Put);
    let flush = tokio::spawn({
        let core = h.core.clone();
        let fh = opened.fh;
        async move { core.flush(fh).await }
    });
    hold.entered().await; // the first upload (If-None-Match: *) is on the wire
    let unlink = tokio::spawn({
        let core = h.core.clone();
        async move { core.unlink(ROOT_INO, "temp.txt").await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!unlink.is_finished(), "the unlink waits for the upload's InodeLock");
    hold.release();
    flush.await.unwrap().unwrap();
    unlink.await.unwrap().unwrap();
    h.core.release(opened.fh).await;
    assert!(h.api().stat(&p("/temp.txt")).await.is_err(), "the uploaded file was deleted after all");
    assert!(matches!(h.core.lookup(ROOT_INO, "temp.txt").await.unwrap(), Lookup::NotFound { .. }));
}
```

Run: `cargo test -p mindmount-mount --test namespace`
Expected: FAIL to compile (`rename`, `unlink`, `mkdir`, `rmdir` missing).

- [ ] **Step 2: Implement**

Add to `src/core/mod.rs`:

```rust
    /// Implicit folders above `path` may vanish or appear with it: drop their records.
    pub(crate) fn invalidate_ancestors(&self, path: &FsPath) {
        let mut meta = self.inner.meta.lock().unwrap();
        for ancestor in path.ancestors() {
            meta.invalidate(&ancestor);
        }
    }
```

`src/core/namespace.rs`:

```rust
use std::time::SystemTime;

use mindmount_proto::error::ErrorCode;
use mindmount_proto::path::FsPath;
use uuid::Uuid;

use crate::attr::{Attr, Entry, Ino, Kind, ROOT_INO, STATUS_DIR_INO};
use crate::errno::{Errno, Op, errno_for};
use crate::inodes::Origin;
use crate::names::{STATUS_DIR_NAME, join_errno};

use super::MountCore;

/// What `rename` found at the destination.
enum Target {
    Free,
    File { ino: Option<Ino>, etag: Option<String> },
    Folder,
    LocalFolder,
}

impl MountCore {
    pub async fn mkdir(&self, parent: Ino, name: &str) -> Result<Entry, Errno> {
        self.check_writable_mount()?;
        self.refuse_virtual(parent, name)?;
        let parent_path = self.path_of(parent)?;
        self.check_create_name(&parent_path, name)?;
        let path = parent_path.join(name).map_err(join_errno)?;
        if self.local_entry(&path).is_some() || self.fetch_meta(&path).await?.is_some() {
            return Err(Errno::EEXIST);
        }
        let ino = self.inner.inodes.lock().unwrap().add_local(&path, Kind::Dir, Origin::LocalFolder);
        Ok(self.entry(Attr::new(ino, Kind::Dir, 0, SystemTime::now(), true, self.owner())))
    }

    pub async fn rmdir(&self, parent: Ino, name: &str) -> Result<(), Errno> {
        self.check_writable_mount()?;
        self.refuse_virtual(parent, name)?;
        let path = self.child_path(parent, name)?;
        let (known, origin) = {
            let inodes = self.inner.inodes.lock().unwrap();
            let ino = inodes.find(&path);
            (ino.is_some(), ino.and_then(|ino| inodes.get(ino)).map(|i| i.origin))
        };
        if self.inner.inodes.lock().unwrap().has_local_descendants(&path) {
            return Err(Errno::ENOTEMPTY);
        }
        if origin == Some(Origin::LocalFolder) {
            self.inner.inodes.lock().unwrap().remove_local(&path);
            return Ok(());
        }
        let meta = match self.fetch_meta(&path).await? {
            Some(meta) => meta,
            // The last file below an implicit folder was just deleted (`rm -r`).
            None if known => {
                self.inner.inodes.lock().unwrap().detach(&path);
                return Ok(());
            }
            None => return Err(Errno::ENOENT),
        };
        if Kind::of(&meta) != Kind::Dir {
            return Err(Errno::ENOTDIR);
        }
        if meta.implicit {
            return Err(Errno::ENOTEMPTY);
        }
        // An anchor carries permissions and is managed through the API (spec "Folders").
        let page = self.inner.remote.list_page(&path, None).await.map_err(|error| errno_for(&error, Op::List))?;
        if page.entries.is_empty() { Err(Errno::EPERM) } else { Err(Errno::ENOTEMPTY) }
    }

    pub async fn unlink(&self, parent: Ino, name: &str) -> Result<(), Errno> {
        self.check_writable_mount()?;
        self.refuse_virtual(parent, name)?;
        let path = self.child_path(parent, name)?;
        let ino = self.inner.inodes.lock().unwrap().find(&path);
        // Concurrency model rule 1: an upload of this file finishes first, so a pending
        // create is either still local (forget it) or on the server (delete it there).
        let _inode = match ino {
            Some(ino) => Some(self.lock_inode(ino).await),
            None => None,
        };
        let origin = ino.and_then(|ino| self.inner.inodes.lock().unwrap().get(ino).map(|i| i.origin));
        if origin == Some(Origin::PendingCreate) {
            // Never reached the server: forget it locally.
            self.inner.inodes.lock().unwrap().detach(&path);
            return Ok(());
        }
        let meta = self.fetch_meta(&path).await?.ok_or(Errno::ENOENT)?;
        if Kind::of(&meta) == Kind::Dir {
            return Err(Errno::EISDIR);
        }
        let base = ino.and_then(|ino| self.base_etag_for(ino, meta.etag.as_deref())).or(meta.etag.clone());
        self.inner.remote.delete(&path, base, Uuid::new_v4()).await.map_err(|error| {
            self.log_failure("unlink", &path, errno_for(&error, Op::Delete), &error.to_string())
        })?;
        self.inner.inodes.lock().unwrap().detach(&path);
        self.inner.meta.lock().unwrap().invalidate(&path);
        self.invalidate_ancestors(&path);
        Ok(())
    }

    /// Spec "Rename": a server move; replacing a file is conditional on the target's base
    /// ETag; a destination that appeared since the mount looked fails with `ESTALE`.
    pub async fn rename(&self, parent: Ino, name: &str, new_parent: Ino, new_name: &str, no_replace: bool) -> Result<(), Errno> {
        self.check_writable_mount()?;
        self.refuse_virtual(parent, name)?;
        self.refuse_virtual(new_parent, new_name)?;
        let from = self.child_path(parent, name)?;
        let to_parent = self.path_of(new_parent)?;
        self.check_create_name(&to_parent, new_name)?;
        let to = to_parent.join(new_name).map_err(join_errno)?;
        if from == to {
            return Ok(());
        }

        let (source_ino, target_ino) = {
            let inodes = self.inner.inodes.lock().unwrap();
            (inodes.find(&from), inodes.find(&to))
        };
        // Concurrency model rule 1: both files' uploads finish first, and none starts until
        // the move and the inode table agree again. A folder rename also moves the files
        // being written below it, so their InodeLocks are taken too. All in ascending inode
        // order (rule 2).
        let writers: Vec<Ino> = self
            .inner
            .files
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, file)| file.write.is_some())
            .map(|(ino, _)| *ino)
            .collect();
        let writers_below: Vec<Ino> = {
            let inodes = self.inner.inodes.lock().unwrap();
            writers
                .into_iter()
                .filter(|ino| inodes.get(*ino).is_some_and(|inode| inode.path != from && inode.path.is_same_or_descendant_of(&from)))
                .collect()
        };
        let known: Vec<Ino> = source_ino.into_iter().chain(target_ino).chain(writers_below).collect();
        let _inodes = self.lock_inodes(&known).await;
        if let Some(ino) = source_ino
            && self.path_of(ino).ok().as_ref() != Some(&from)
        {
            return Err(Errno::ENOENT); // renamed or removed while this rename waited
        }
        let source_origin = source_ino.and_then(|ino| self.inner.inodes.lock().unwrap().get(ino).map(|i| i.origin));
        let target = self.rename_target(&to).await?;
        if no_replace && !matches!(target, Target::Free) {
            return Err(Errno::EEXIST);
        }

        if source_origin == Some(Origin::LocalFolder) {
            return match target {
                Target::Free => {
                    self.inner.inodes.lock().unwrap().rename(&from, &to);
                    Ok(())
                }
                _ => Err(Errno::EEXIST),
            };
        }
        if source_origin == Some(Origin::PendingCreate)
            && let Some(state) = source_ino.and_then(|ino| self.write_state(ino))
        {
            // A temp file not uploaded yet: upload it first, then move it. This rename holds
            // the source's InodeLock, as `commit` requires.
            self.commit(&mut *state.lock().await).await?;
        }
        let source = self.fetch_meta(&from).await?.ok_or(Errno::ENOENT)?;
        let source_is_dir = Kind::of(&source) == Kind::Dir;

        let (overwrite, target_if_match) = match target {
            Target::Free => (false, None),
            Target::LocalFolder if source_is_dir => {
                self.inner.inodes.lock().unwrap().remove_local(&to);
                (false, None)
            }
            Target::LocalFolder | Target::Folder if !source_is_dir => return Err(Errno::EISDIR),
            Target::LocalFolder | Target::Folder => return Err(Errno::ENOTEMPTY),
            Target::File { .. } if source_is_dir => return Err(Errno::ENOTDIR),
            Target::File { ino, etag } => {
                let base = ino.and_then(|ino| self.base_etag_for(ino, etag.as_deref())).or(etag);
                (true, base)
            }
        };

        let result = self.inner.remote.move_path(&from, &to, overwrite, target_if_match, Uuid::new_v4()).await;
        if let Err(error) = result {
            let errno = match error.code() {
                // The destination appeared after the mount looked (spec "Rename").
                Some(ErrorCode::AlreadyExists) if !overwrite => Errno::ESTALE,
                _ => errno_for(&error, Op::Move),
            };
            return Err(self.log_failure("rename", &to, errno, &format!("from {from}: {error}")));
        }
        self.inner.inodes.lock().unwrap().rename(&from, &to);
        {
            let mut meta = self.inner.meta.lock().unwrap();
            meta.invalidate_subtree(&from);
            meta.invalidate_subtree(&to);
        }
        self.invalidate_ancestors(&from);
        self.invalidate_ancestors(&to);
        Ok(())
    }

    async fn rename_target(&self, to: &FsPath) -> Result<Target, Errno> {
        if let Some(entry) = self.local_entry(to) {
            return Ok(match entry.attr.kind {
                Kind::Dir => Target::LocalFolder,
                _ => Target::File { ino: Some(entry.attr.ino), etag: None },
            });
        }
        Ok(match self.fetch_meta(to).await? {
            None => Target::Free,
            Some(meta) if Kind::of(&meta) == Kind::Dir => Target::Folder,
            Some(meta) => Target::File { ino: self.inner.inodes.lock().unwrap().find(to), etag: meta.etag },
        })
    }

    /// The status folder is read-only and its name is reserved at the root.
    fn refuse_virtual(&self, parent: Ino, name: &str) -> Result<(), Errno> {
        match (parent, name) {
            (STATUS_DIR_INO, _) => Err(Errno::EROFS),
            (ROOT_INO, STATUS_DIR_NAME) => Err(Errno::EPERM),
            _ => Ok(()),
        }
    }
}
```

Also call `self.refuse_virtual(parent, name)?` at the top of `create` in `write.rs` (after
`check_writable_mount`), so creating inside `/.mindmount/` is `EROFS`; make `refuse_virtual`
`pub(crate)`.

- [ ] **Step 3: Run**

Run: `cargo test -p mindmount-mount --test namespace`
Expected: PASS (14 tests). Then the full crate: `cargo test -p mindmount-mount` → PASS.

- [ ] **Step 4: Lint and commit**

```bash
cargo fmt --all && cargo clippy --all-targets -- -D warnings
git add crates/mindmount-mount
git commit -m "feat(mindmount): mount rename, unlink, local folders and rmdir

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 10: Status file, failure behaviour and shutdown flush

**Files:**
- Create: `src/core/shutdown.rs`, `tests/failures.rs`
- Modify: `src/core/lookup.rs` (real `render_status`), `src/core/mod.rs` (`mod shutdown;`,
  `ShutdownReport`), `src/lib.rs` (re-export `ShutdownReport`), `tests/common/mod.rs`
  (`status_text`)

**Interfaces:**
- Consumes: `Remote::{counts, health}`, `ContentCache::{used_bytes, capacity}`,
  `token_expiry`, `commit` (under `lock_inode`, Concurrency model rule 1); the test proxy
  and `Harness::behind_proxy` from Task 7 (modes `Pass`, `Refuse`, `Hang`).
- Produces: `MountCore::shutdown(&self, deadline: Duration) -> ShutdownReport`
  (`ShutdownReport { saved: usize, failed: Vec<FsPath> }`); the status file body.

**Recorded deviation (interrupts):** fuser 0.18 answers `FUSE_INTERRUPT` with `ENOSYS`
(`src/request.rs`: "TODO: handle FUSE_INTERRUPT"), after which the kernel stops sending
interrupts. A request interrupted with Ctrl-C therefore completes when its own timeout
fires (≤ 10 s for metadata, the stall timeout for downloads) instead of returning `EINTR`
at once; `SIGKILL` still ends the process immediately. Supporting interrupts needs a fuser
patch; it is listed under follow-ups in the README (Task 13), not built here.

- [ ] **Step 1: The status body and shutdown — tests first**

The breakable proxy and `Harness::behind_proxy` already exist (Task 7). In
`tests/common/mod.rs` add:

```rust
impl Harness {
    pub async fn status_text(&self) -> String {
        use mindmount_mount::attr::STATUS_FILE_INO;
        let opened = self.core.open(STATUS_FILE_INO, OpenMode::read_only()).await.unwrap();
        let bytes = self.core.read(opened.fh, 0, 64 * 1024).await.unwrap();
        self.core.release(opened.fh).await;
        String::from_utf8(bytes.to_vec()).unwrap()
    }
}
```

`tests/failures.rs`:

```rust
mod common;

use std::time::{Duration, Instant};

use mindmount_mount::attr::ROOT_INO;
use mindmount_mount::errno::Errno;
use common::proxy::Mode;
use common::{Harness, p};

#[tokio::test]
async fn the_status_file_reports_requests_and_reachability() {
    let h = Harness::new().await;
    h.put("/a", "x").await;
    h.ino("/a").await;
    let status = h.status_text().await;
    assert!(status.contains("reachable: yes"), "{status}");
    assert!(status.contains("requests: stat=1"), "{status}");
    assert!(status.contains("dirty_buffers: 0"), "{status}");
}

#[tokio::test]
async fn a_stopped_server_fails_fast_and_the_mount_recovers() {
    let (h, proxy) = Harness::behind_proxy().await;
    h.put("/a", "x").await;
    proxy.set(Mode::Refuse);
    let started = Instant::now();
    assert_eq!(h.core.lookup(ROOT_INO, "a").await, Err(Errno::EIO));
    assert!(started.elapsed() < Duration::from_millis(900));
    assert!(h.status_text().await.contains("reachable: no"));
    assert!(h.core.error_log_text().contains("stat /a EIO"));
    proxy.set(Mode::Pass);
    assert!(h.core.lookup(ROOT_INO, "a").await.is_ok());
}

#[tokio::test]
async fn a_hung_server_times_out_without_blocking_other_requests() {
    let (h, proxy) = Harness::behind_proxy().await;
    h.put("/a", "x").await;
    h.put("/b", "x").await;
    proxy.set(Mode::Hang);
    let core = h.core.clone();
    let hung = tokio::spawn(async move {
        let started = Instant::now();
        (core.lookup(ROOT_INO, "a").await, started.elapsed())
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    proxy.set(Mode::Pass);
    let started = Instant::now();
    assert!(h.core.lookup(ROOT_INO, "b").await.is_ok(), "a new connection is not hung");
    assert!(started.elapsed() < Duration::from_millis(500));
    let (result, took) = hung.await.unwrap();
    assert_eq!(result, Err(Errno::ETIMEDOUT));
    assert!(took < Duration::from_secs(3));
}

#[tokio::test]
async fn a_failed_upload_keeps_the_buffer_and_the_next_flush_saves_it() {
    let (h, proxy) = Harness::behind_proxy().await;
    let (root, _) = h.parent_and_name("/x").await;
    let mode = mindmount_mount::OpenMode { write: true, ..Default::default() };
    let (_, opened) = h.core.create(root, "kept.txt", mode).await.unwrap();
    h.core.write(opened.fh, 0, bytes::Bytes::from_static(b"precious")).await.unwrap();
    proxy.set(Mode::Refuse);
    assert_eq!(h.core.flush(opened.fh).await, Err(Errno::EIO));
    proxy.set(Mode::Pass);
    h.core.fsync(opened.fh).await.unwrap();
    h.core.release(opened.fh).await;
    assert_eq!(h.server_bytes("/kept.txt").await, b"precious");
}

#[tokio::test]
async fn shutdown_saves_dirty_buffers() {
    let h = Harness::new().await;
    let (root, _) = h.parent_and_name("/x").await;
    let mode = mindmount_mount::OpenMode { write: true, ..Default::default() };
    let (_, opened) = h.core.create(root, "late.txt", mode).await.unwrap();
    h.core.write(opened.fh, 0, bytes::Bytes::from_static(b"unflushed")).await.unwrap();
    let report = h.core.shutdown(Duration::from_secs(5)).await;
    assert_eq!((report.saved, report.failed.len()), (1, 0));
    assert_eq!(h.server_bytes("/late.txt").await, b"unflushed");
}

#[tokio::test]
async fn the_status_file_shows_the_token_expiry() {
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("token");
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"exp":2000000000}"#);
    std::fs::write(&token, format!("h.{payload}.s")).unwrap();
    let h = Harness::with_config(|c| c.token_file = Some(token.clone())).await;
    assert!(h.status_text().await.contains("token_expires: 2033-05-18T03:33:20"));
    let _ = p("/");
}
```

Add the dev-dependency `cargo add -p mindmount-mount --dev base64`.

Run: `cargo test -p mindmount-mount --test failures`
Expected: FAIL (`shutdown` missing; the status body has no `reachable:` line).

- [ ] **Step 2: Implement**

Replace `render_status` in `src/core/lookup.rs`:

```rust
    /// `/.mindmount/status`: one `key: value` per line, for people and health checks.
    pub(crate) fn render_status(&self) -> String {
        let config = &self.inner.config;
        let health = self.inner.remote.health();
        let counts = self.inner.remote.counts();
        let never = || "never".to_owned();
        let token = config
            .token_file
            .as_deref()
            .and_then(crate::status::token_expiry)
            .map_or_else(|| "unknown".to_owned(), |t| t.to_rfc3339());
        format!(
            "server: {}\nroot: {}\nread_only: {}\nreachable: {}\nlast_success: {}\nlast_error: {}\n\
             token_expires: {}\ndirty_buffers: {}\ncache_bytes: {}/{}\n\
             requests: stat={} list={} get={} range={} put={} append={} delete={} move={} read_batch={} total={}\n",
            config.server_label,
            config.root,
            config.read_only,
            if health.reachable || health.last_error.is_none() { "yes" } else { "no" },
            health.last_success.map_or_else(never, |t| t.to_rfc3339()),
            health.last_error.unwrap_or_else(|| "none".to_owned()),
            token,
            self.dirty_buffer_count(),
            self.inner.content.used_bytes(),
            self.inner.content.capacity(),
            counts.stat, counts.list, counts.get, counts.range, counts.put, counts.append,
            counts.delete, counts.moves, counts.read_batch, counts.total(),
        )
    }

    fn dirty_buffer_count(&self) -> usize {
        let states: Vec<_> = self.inner.files.lock().unwrap().values().filter_map(|f| f.write.clone()).collect();
        states.iter().filter(|state| state.try_lock().map_or(true, |s| s.dirty)).count()
    }
```

(`reachable` is `yes` before the first request, so a fresh mount's probe passes.)

`src/core/shutdown.rs`:

```rust
use std::time::{Duration, Instant};

use mindmount_proto::path::FsPath;

use crate::errno::Errno;

use super::MountCore;

#[derive(Debug, Default)]
pub struct ShutdownReport {
    pub saved: usize,
    pub failed: Vec<FsPath>,
}

impl MountCore {
    /// Uploads every dirty buffer within `deadline` (spec: SIGTERM or unmount), logging the
    /// files it could not save.
    pub async fn shutdown(&self, deadline: Duration) -> ShutdownReport {
        let until = Instant::now() + deadline;
        let states: Vec<_> = self
            .inner
            .files
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(ino, file)| file.write.clone().map(|state| (*ino, state)))
            .collect();
        let mut report = ShutdownReport::default();
        for (ino, state) in states {
            let remaining = until.saturating_duration_since(Instant::now());
            let outcome = tokio::time::timeout(remaining, async {
                // `commit` runs under the file's InodeLock (Concurrency model rule 1).
                let _inode = self.lock_inode(ino).await;
                let mut state = state.lock().await;
                let was_dirty = state.dirty;
                let path = self.path_of(state.ino).ok();
                (self.commit(&mut state).await.map(|()| was_dirty), path)
            })
            .await;
            match outcome {
                Ok((Ok(true), _)) => report.saved += 1,
                Ok((Ok(false), _)) => {}
                Ok((Err(_), path)) => self.shutdown_failure(&mut report, path),
                Err(_) => self.shutdown_failure(&mut report, None),
            }
        }
        report
    }

    fn shutdown_failure(&self, report: &mut ShutdownReport, path: Option<FsPath>) {
        let path = path.unwrap_or_else(FsPath::root);
        self.inner.errors.record("shutdown", &path, Errno::EIO, "not saved before shutdown");
        report.failed.push(path);
    }
}
```

`src/lib.rs`: `pub use core::{MountCore, ShutdownReport};` (re-export `ShutdownReport` from
`core::shutdown` in `core/mod.rs` with `pub use shutdown::ShutdownReport;`).

- [ ] **Step 3: Run**

Run: `cargo test -p mindmount-mount --test failures`
Expected: PASS (6 tests). Then `cargo test -p mindmount-mount` → PASS.

- [ ] **Step 4: Lint and commit**

```bash
cargo fmt --all && cargo clippy --all-targets -- -D warnings
git add crates/mindmount-mount
git commit -m "feat(mindmount): mount status file, failure handling and shutdown flush

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 11: Recursive reads — the walk detector and subtree snapshots

**Files:**
- Create: `src/prefetch.rs`, `tests/prefetch.rs`
- Modify: `src/core/dir.rs` (trigger in `opendir`, shortcut in `list_server_folder`),
  `src/core/mod.rs` (`detector`, `snapshots` fields; `read_subtree`), `src/lib.rs`
  (uncomment `prefetch`)

**Interfaces:**
- Consumes: `Remote::read_batch_page` (Plan 4: entries are files, links and anchors in path
  byte order; implicit folders are derived from paths), `ContentCache::insert`, `record_meta`.
- Produces: `RecursiveDetector::{new, observe}`, `SubtreeSnapshot::{build, children, is_fresh, covers}`;
  crate-private `MountCore::read_subtree(&self, root: &FsPath)`.

**The heuristic (resolves the spec's open question):** a *walk* is a run of `opendir`
calls, each within `recursive_window` (2 s) of the previous one, where every call after
the first is inside the first call's folder. When a run reaches `recursive_min_opendirs`
(3) calls — e.g. `find /tree` opening `/tree`, `/tree/a`, `/tree/a/a` — the mount reads the
run's root with the resumable `read-batch` prefix mode (metadata for everything below, and
the content of text files up to `prefetch_inline_max_bytes`, 64 KiB). Later `opendir`s
under that root are answered from the snapshot while it is fresh (`metadata_freshness`,
1 s); a longer walk re-reads it. A single `ls`, or `ls` of sibling folders, never
prefetches. Snapshots larger than `MAX_SUBTREE_PAGES` (50) pages are abandoned and the walk
falls back to per-folder listing.

**Freshness ruling:** inside a fresh snapshot, new names from other mounts appear within
1 s instead of at once — the price of `find` costing a few calls instead of one per folder
(spec "Recursive reads" requires the latter). Outside a recursive walk, each `opendir`
still re-lists.

- [ ] **Step 1: Detector and snapshot, unit tests first**

`src/prefetch.rs`:

```rust
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use mindmount_proto::api::ReadBatchItem;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, NodeKind};

/// Abandon subtree reads longer than this many pages (fall back to per-folder listing).
pub const MAX_SUBTREE_PAGES: usize = 50;

/// Spots a recursive walk from the sequence of `opendir` calls.
pub struct RecursiveDetector {
    window: Duration,
    min_run: usize,
    run: Option<(FsPath, usize, Instant)>,
}

impl RecursiveDetector {
    pub fn new(window: Duration, min_run: usize) -> Self {
        Self { window, min_run, run: None }
    }

    /// Records an `opendir` of `path`; returns the walk's root once the walk is long enough.
    pub fn observe(&mut self, path: &FsPath, now: Instant) -> Option<FsPath> {
        if let Some((root, count, last)) = &mut self.run
            && now.duration_since(*last) <= self.window
            && path != root
            && path.is_same_or_descendant_of(root)
        {
            *count += 1;
            *last = now;
            return (*count >= self.min_run).then(|| root.clone());
        }
        self.run = Some((path.clone(), 1, now));
        None
    }
}

/// Every entry below `root` at one moment, grouped by folder, in name order.
pub struct SubtreeSnapshot {
    pub root: FsPath,
    taken: Instant,
    folders: HashMap<FsPath, Vec<EntryMeta>>,
}

impl SubtreeSnapshot {
    /// `items` are `read-batch` prefix entries (files, links, anchors). Implicit folders
    /// are derived from paths and inherit `root_can_write`; the next plain listing of a
    /// folder corrects its permissions.
    pub fn build(root: FsPath, root_can_write: bool, items: Vec<ReadBatchItem>) -> Self {
        let mut folders: HashMap<FsPath, BTreeMap<String, EntryMeta>> = HashMap::new();
        folders.entry(root.clone()).or_default();
        for item in items {
            let Some(meta) = item.meta else { continue };
            if item.path == root || !item.path.is_same_or_descendant_of(&root) {
                continue;
            }
            if meta.kind == NodeKind::Dir {
                folders.entry(item.path.clone()).or_default();
            }
            insert_with_ancestors(&mut folders, &root, &item.path, meta, root_can_write);
        }
        let folders = folders
            .into_iter()
            .map(|(path, children)| (path, children.into_values().collect()))
            .collect();
        Self { root, taken: Instant::now(), folders }
    }

    pub fn is_fresh(&self, freshness: Duration) -> bool {
        self.taken.elapsed() < freshness
    }

    pub fn covers(&self, path: &FsPath) -> bool {
        path.is_same_or_descendant_of(&self.root)
    }

    /// The entries of `folder`, or `None` when `folder` is not a folder in the snapshot.
    pub fn children(&self, folder: &FsPath) -> Option<&[EntryMeta]> {
        self.folders.get(folder).map(Vec::as_slice)
    }
}

fn insert_with_ancestors(
    folders: &mut HashMap<FsPath, BTreeMap<String, EntryMeta>>,
    root: &FsPath,
    path: &FsPath,
    meta: EntryMeta,
    can_write: bool,
) {
    let mut child = path.clone();
    let mut entry = Some(meta);
    while let Some(parent) = child.parent() {
        let siblings = folders.entry(parent.clone()).or_default();
        let name = child.name().to_owned();
        match entry.take() {
            // The entry itself (an anchor replaces an implicit folder of the same name).
            Some(meta) => {
                siblings.insert(name, meta);
            }
            None if siblings.contains_key(&name) => return,
            None => {
                siblings.insert(name, EntryMeta::implicit_dir(child.clone(), can_write));
            }
        }
        if &parent == root {
            return;
        }
        folders.entry(parent.clone()).or_default();
        child = parent;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    fn file(path: &str) -> ReadBatchItem {
        let path = p(path);
        let mut meta = EntryMeta::implicit_dir(path.clone(), true);
        meta.kind = NodeKind::File;
        meta.implicit = false;
        ReadBatchItem { path, meta: Some(meta), content: None, error: None }
    }

    #[test]
    fn a_walk_into_one_folder_triggers_after_three_opendirs() {
        let mut detector = RecursiveDetector::new(Duration::from_secs(2), 3);
        let now = Instant::now();
        assert_eq!(detector.observe(&p("/tree"), now), None);
        assert_eq!(detector.observe(&p("/tree/a"), now), None);
        assert_eq!(detector.observe(&p("/tree/a/b"), now), Some(p("/tree")));
        assert_eq!(detector.observe(&p("/tree/c"), now), Some(p("/tree")));
    }

    #[test]
    fn sibling_listings_and_slow_walks_do_not_trigger() {
        let mut detector = RecursiveDetector::new(Duration::from_secs(2), 3);
        let now = Instant::now();
        for folder in ["/a", "/b", "/c", "/d"] {
            assert_eq!(detector.observe(&p(folder), now), None);
        }
        detector.observe(&p("/t"), now);
        detector.observe(&p("/t/a"), now + Duration::from_secs(3));
        assert_eq!(detector.observe(&p("/t/a/b"), now + Duration::from_secs(3)), None);
    }

    #[test]
    fn the_snapshot_derives_implicit_folders_in_name_order() {
        let snapshot = SubtreeSnapshot::build(
            p("/tree"),
            true,
            vec![file("/tree/b/x.txt"), file("/tree/a/y/z.txt"), file("/tree/top.txt")],
        );
        let names = |folder: &str| -> Vec<String> {
            snapshot.children(&p(folder)).unwrap().iter().map(|m| m.name.clone()).collect()
        };
        assert_eq!(names("/tree"), ["a", "b", "top.txt"]);
        assert_eq!(names("/tree/a"), ["y"]);
        assert_eq!(names("/tree/a/y"), ["z.txt"]);
        assert!(snapshot.children(&p("/tree/top.txt")).is_none());
    }
}
```

Run: `cargo test -p mindmount-mount --lib prefetch` → PASS (3 tests).

- [ ] **Step 2: Write the failing walk tests**

`tests/prefetch.rs`:

```rust
mod common;

use std::future::Future;
use std::pin::Pin;

use mindmount_mount::attr::{Ino, Kind, ROOT_INO};
use mindmount_mount::OpenMode;
use mindmount_proto::api::WriteBatchItem;
use common::{Harness, p};

/// 4 × 4 × 4 folders with 2 small text files each (128 files, 84 folders).
async fn seed_tree(h: &Harness) {
    let mut items = Vec::new();
    for a in 0..4 {
        for b in 0..4 {
            for c in 0..4 {
                for f in 0..2 {
                    items.push(WriteBatchItem {
                        path: p(&format!("/tree/d{a}/d{b}/d{c}/f{f}.txt")),
                        content: format!("line {a}{b}{c}{f}\nNEEDLE\n"),
                        media_type: None,
                        external_key: None,
                        metadata: None,
                        if_version: None,
                    });
                }
            }
        }
    }
    h.api().write_batch(items).await.unwrap();
}

/// `grep -r`: depth-first, opendir + readdir every folder, open + read every file.
fn walk<'a>(h: &'a Harness, ino: Ino) -> Pin<Box<dyn Future<Output = usize> + 'a>> {
    Box::pin(async move {
        let fh = h.core.opendir(ino).await.unwrap();
        let items = h.core.readdir(fh, 0).unwrap();
        h.core.releasedir(fh);
        let mut matches = 0;
        for item in items.into_iter().skip(2) {
            match item.attr.kind {
                Kind::Dir => matches += walk(h, item.attr.ino).await,
                Kind::File => {
                    let opened = h.core.open(item.attr.ino, OpenMode::read_only()).await.unwrap();
                    let bytes = h.core.read(opened.fh, 0, 128 * 1024).await.unwrap();
                    h.core.release(opened.fh).await;
                    matches += usize::from(bytes.windows(6).any(|w| w == b"NEEDLE"));
                }
                Kind::Symlink => {}
            }
        }
        matches
    })
}

#[tokio::test]
async fn a_recursive_walk_reads_the_subtree_instead_of_every_folder_and_file() {
    let h = Harness::new().await;
    seed_tree(&h).await;
    let tree = h.ino("/tree").await;
    let before = h.counts();
    assert_eq!(walk(&h, tree).await, 128);
    let used = h.counts().since(&before);
    assert!(used.read_batch >= 1, "{used:?}");
    assert!(used.list <= 3, "only the opendirs before the walk was recognised: {used:?}");
    assert_eq!(used.get, 0, "file content came inline with the subtree read: {used:?}");
    assert!(used.total() <= 10, "{used:?}");
}

#[tokio::test]
async fn a_single_listing_never_prefetches() {
    let h = Harness::new().await;
    seed_tree(&h).await;
    // `ls` of three sibling folders: no call is inside the first one's folder.
    for folder in ["/tree/d0", "/tree/d1", "/tree/d2"] {
        let fh = h.core.opendir(h.ino(folder).await).await.unwrap();
        h.core.releasedir(fh);
    }
    assert_eq!(h.counts().read_batch, 0);
    let _ = ROOT_INO;
}
```

Run: `cargo test -p mindmount-mount --test prefetch`
Expected: the first test FAILS (`read_batch == 0`, many `list`/`get` calls).

- [ ] **Step 3: Wire it into the core**

`Inner` gains:

```rust
    pub detector: Mutex<crate::prefetch::RecursiveDetector>,
    pub snapshots: Mutex<Vec<Arc<crate::prefetch::SubtreeSnapshot>>>,
```

initialised with `RecursiveDetector::new(config.recursive_window, config.recursive_min_opendirs)`
and an empty `Vec`.

In `opendir` (`src/core/dir.rs`), before listing a server folder:

```rust
            let walk_root = self.inner.detector.lock().unwrap().observe(&path, std::time::Instant::now());
            if let Some(root) = walk_root
                && self.fresh_snapshot(&path).is_none()
            {
                self.read_subtree(&root).await;
            }
```

At the top of `list_server_folder`:

```rust
        if let Some(snapshot) = self.fresh_snapshot(path)
            && let Some(children) = snapshot.children(path)
        {
            let mut entries = Vec::with_capacity(children.len());
            for meta in children.iter().cloned() {
                let child = path.join(&meta.name).map_err(join_errno)?;
                entries.push((meta.name.clone(), self.record_meta(&child, meta)));
            }
            return Ok(entries);
        }
```

Add to `src/core/mod.rs`:

```rust
use crate::prefetch::{MAX_SUBTREE_PAGES, SubtreeSnapshot};

impl MountCore {
    pub(crate) fn fresh_snapshot(&self, path: &FsPath) -> Option<Arc<SubtreeSnapshot>> {
        let freshness = self.inner.config.metadata_freshness;
        self.inner
            .snapshots
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.covers(path) && s.is_fresh(freshness))
            .cloned()
    }

    /// Reads everything below `root` (spec "Recursive reads"). Failures are not errors:
    /// the walk continues with per-folder listing.
    pub(crate) async fn read_subtree(&self, root: &FsPath) {
        let can_write = self.inner.meta.lock().unwrap().latest(root).is_none_or(|m| m.can_write);
        let mut items = Vec::new();
        let mut cursor = None;
        for _ in 0..MAX_SUBTREE_PAGES {
            let page = match self
                .inner
                .remote
                .read_batch_page(root, cursor.take(), self.inner.config.prefetch_inline_max_bytes)
                .await
            {
                Ok(page) => page,
                Err(_) => return,
            };
            items.extend(page.items);
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => {
                    self.store_inline_content(&items);
                    let snapshot = Arc::new(SubtreeSnapshot::build(root.clone(), can_write, items));
                    let freshness = self.inner.config.metadata_freshness;
                    let mut snapshots = self.inner.snapshots.lock().unwrap();
                    snapshots.retain(|s| s.is_fresh(freshness) && !s.root.is_same_or_descendant_of(root));
                    snapshots.push(snapshot);
                    return;
                }
            }
        }
    }

    fn store_inline_content(&self, items: &[mindmount_proto::api::ReadBatchItem]) {
        for item in items {
            if let (Some(meta), Some(content)) = (&item.meta, &item.content)
                && let (Some(node), Some(version)) = (meta.node_id, meta.version)
            {
                let _ = self.inner.content.insert(ContentKey::whole(node, version), content.as_bytes());
            }
        }
    }
}
```

- [ ] **Step 4: Run**

Run: `cargo test -p mindmount-mount --test prefetch`
Expected: PASS (2 tests). Then `cargo test -p mindmount-mount` → PASS.

- [ ] **Step 5: Lint and commit**

```bash
cargo fmt --all && cargo clippy --all-targets -- -D warnings
git add crates/mindmount-mount
git commit -m "feat(mindmount): mount reads a subtree once a recursive walk is detected

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 12: The fuser adapter, the runner and `mindmount mount`

**Files:**
- Create: `crates/mindmount-mount/src/adapter.rs`, `crates/mindmount-mount/src/runner.rs`
  (both `#[cfg(target_os = "linux")]`)
- Create: `crates/mindmount-cli/src/mount.rs`, `docker/dev/linux-check.sh`
- Modify: `crates/mindmount-mount/src/lib.rs`, `src/core/mod.rs` (`pub fn attr_ttl(&self) -> Duration`),
  `crates/mindmount-cli/Cargo.toml` (`mount` feature), `crates/mindmount-cli/src/main.rs`,
  `crates/mindmount-cli/src/commands.rs` (`Connection` args become `global = true`)

**Interfaces:**
- Consumes: the whole Core API; fuser 0.18 (`Filesystem` with `&self` methods,
  `Config { mount_options, acl, n_threads, .. }`, `SessionACL::All`, `Session::{new, notifier,
  unmount_callable, run}`, `Notifier::inval_inode(INodeNo, i64, i64)`, `InitFlags`,
  `FopenFlags`, `RenameFlags`).
- Produces: `adapter::{Mindmount, FuseNotifier}`, `runner::{run, process_owner}`,
  CLI `mindmount mount <mountpoint> [--root P] [--read-only] [--token-file F] [--uid N --gid N]
  [--cache-dir D] [--config F]` (plus the global `--server`, `--token`, `--tenant`).

**Investigations recorded here (spec "Open questions"):**
- **FUSE fd passing:** fuser 0.18 has `Session::from_fd(fs, OwnedFd, SessionACL, Config)`,
  so starting from a `/dev/fuse` descriptor passed in by a node-level driver is feasible
  without `privileged`. Not built; the README (Task 13) documents it.
- **Interrupts:** see Task 10's recorded deviation.

- [ ] **Step 1: Adapter — compile-checked unit tests first**

`crates/mindmount-mount/src/adapter.rs`:

```rust
//! Linux only: `fuser::Filesystem` over `MountCore`. Every request is moved onto a tokio
//! task that calls the core and replies from that task (fuser replies are `Send`), so a
//! slow request never blocks another.

use std::ffi::OsStr;
use std::future::Future;
use std::io;
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use fuser::{
    Errno as FuseErrno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation,
    INodeNo, InitFlags, KernelConfig, LockOwner, Notifier, OpenFlags, RenameFlags, ReplyAttr,
    ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry,
    ReplyOpen, ReplyWrite, Request, TimeOrNow, WriteFlags,
};
use tokio::runtime::Handle;

use crate::attr::{Attr, Ino, Kind, Lookup, OpenMode, Opened, SetAttr};
use crate::core::MountCore;
use crate::errno::Errno;
use crate::notify::KernelNotifier;

const BLOCK_SIZE: u32 = 4096;

pub struct Mindmount {
    core: MountCore,
    runtime: Handle,
}

impl Mindmount {
    pub fn new(core: MountCore, runtime: Handle) -> Self {
        Self { core, runtime }
    }

    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        self.runtime.spawn(task);
    }
}

/// `inval_inode` with offset -1 drops attributes only (see `KernelNotifier`).
pub struct FuseNotifier(pub Arc<OnceLock<Notifier>>);

impl KernelNotifier for FuseNotifier {
    fn inval_inode(&self, ino: Ino) {
        if let Some(notifier) = self.0.get()
            && let Err(error) = notifier.inval_inode(INodeNo(ino), -1, 0)
        {
            tracing::debug!(%error, ino, "inval_inode");
        }
    }

    fn inval_entry(&self, parent: Ino, name: &str) {
        if let Some(notifier) = self.0.get()
            && let Err(error) = notifier.inval_entry(INodeNo(parent), OsStr::new(name))
        {
            tracing::debug!(%error, parent, name, "inval_entry");
        }
    }
}

fn fuse_errno(errno: Errno) -> FuseErrno {
    FuseErrno::from_i32(errno.0)
}

pub(crate) fn file_attr(attr: &Attr) -> FileAttr {
    let kind = match attr.kind {
        Kind::File => FileType::RegularFile,
        Kind::Dir => FileType::Directory,
        Kind::Symlink => FileType::Symlink,
    };
    FileAttr {
        ino: INodeNo(attr.ino),
        size: attr.size,
        blocks: attr.size.div_ceil(512),
        atime: attr.mtime,
        mtime: attr.mtime,
        ctime: attr.mtime,
        crtime: attr.mtime,
        kind,
        perm: attr.perm,
        nlink: if attr.kind == Kind::Dir { 2 } else { 1 },
        uid: attr.uid,
        gid: attr.gid,
        rdev: 0,
        blksize: BLOCK_SIZE,
        flags: 0,
    }
}

/// A negative entry: inode 0 with a TTL makes the kernel cache "not found".
fn negative_attr() -> FileAttr {
    let mut attr = file_attr(&Attr {
        ino: 0,
        kind: Kind::File,
        size: 0,
        mtime: std::time::UNIX_EPOCH,
        perm: 0,
        uid: 0,
        gid: 0,
    });
    attr.ino = INodeNo(0);
    attr
}

pub(crate) fn fopen_flags(opened: &Opened) -> FopenFlags {
    let mut flags = FopenFlags::empty();
    if opened.keep_cache {
        flags |= FopenFlags::FOPEN_KEEP_CACHE;
    }
    if opened.direct_io {
        flags |= FopenFlags::FOPEN_DIRECT_IO;
    }
    flags
}

fn name_of(name: &OsStr) -> Result<String, Errno> {
    name.to_str().map(str::to_owned).ok_or(Errno::EINVAL)
}

fn reply_empty(reply: ReplyEmpty, result: Result<(), Errno>) {
    match result {
        Ok(()) => reply.ok(),
        Err(errno) => reply.error(fuse_errno(errno)),
    }
}

impl Filesystem for Mindmount {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        config
            .add_capabilities(InitFlags::FUSE_ATOMIC_O_TRUNC | InitFlags::FUSE_DO_READDIRPLUS | InitFlags::FUSE_PARALLEL_DIROPS)
            .map_err(|missing| io::Error::other(format!("the kernel lacks FUSE capabilities {missing:?}")))
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let (core, name) = (self.core.clone(), name_of(name));
        self.spawn(async move {
            let result = match name {
                Ok(name) => core.lookup(parent.0, &name).await,
                Err(errno) => Err(errno),
            };
            match result {
                Ok(Lookup::Found(entry)) => reply.entry(&entry.ttl, &file_attr(&entry.attr), Generation(0)),
                Ok(Lookup::NotFound { cache_for }) if !cache_for.is_zero() => {
                    reply.entry(&cache_for, &negative_attr(), Generation(0))
                }
                Ok(Lookup::NotFound { .. }) => reply.error(FuseErrno::ENOENT),
                Err(errno) => reply.error(fuse_errno(errno)),
            }
        });
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let core = self.core.clone();
        self.spawn(async move {
            match core.getattr(ino.0).await {
                Ok(entry) => reply.attr(&entry.ttl, &file_attr(&entry.attr)),
                Err(errno) => reply.error(fuse_errno(errno)),
            }
        });
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<std::time::SystemTime>,
        fh: Option<FileHandle>,
        _crtime: Option<std::time::SystemTime>,
        _chgtime: Option<std::time::SystemTime>,
        _bkuptime: Option<std::time::SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        let core = self.core.clone();
        self.spawn(async move {
            match core.setattr(ino.0, fh.map(|f| f.0), SetAttr { size }).await {
                Ok(entry) => reply.attr(&entry.ttl, &file_attr(&entry.attr)),
                Err(errno) => reply.error(fuse_errno(errno)),
            }
        });
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        let core = self.core.clone();
        self.spawn(async move {
            match core.readlink(ino.0).await {
                Ok(text) => reply.data(text.as_bytes()),
                Err(errno) => reply.error(fuse_errno(errno)),
            }
        });
    }

    fn mkdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, _mode: u32, _umask: u32, reply: ReplyEntry) {
        let (core, name) = (self.core.clone(), name_of(name));
        self.spawn(async move {
            let result = match name {
                Ok(name) => core.mkdir(parent.0, &name).await,
                Err(errno) => Err(errno),
            };
            match result {
                Ok(entry) => reply.entry(&entry.ttl, &file_attr(&entry.attr), Generation(0)),
                Err(errno) => reply.error(fuse_errno(errno)),
            }
        });
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let (core, name) = (self.core.clone(), name_of(name));
        self.spawn(async move {
            let result = match name {
                Ok(name) => core.unlink(parent.0, &name).await,
                Err(errno) => Err(errno),
            };
            reply_empty(reply, result);
        });
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let (core, name) = (self.core.clone(), name_of(name));
        self.spawn(async move {
            let result = match name {
                Ok(name) => core.rmdir(parent.0, &name).await,
                Err(errno) => Err(errno),
            };
            reply_empty(reply, result);
        });
    }

    /// Links are admin-managed (spec "Links").
    fn symlink(&self, _req: &Request, _parent: INodeNo, _name: &OsStr, _target: &std::path::Path, reply: ReplyEntry) {
        reply.error(FuseErrno::EPERM);
    }

    fn link(&self, _req: &Request, _ino: INodeNo, _parent: INodeNo, _name: &OsStr, reply: ReplyEntry) {
        reply.error(FuseErrno::EPERM);
    }

    fn mknod(&self, _req: &Request, _parent: INodeNo, _name: &OsStr, _mode: u32, _umask: u32, _rdev: u32, reply: ReplyEntry) {
        reply.error(FuseErrno::EPERM);
    }

    fn rename(&self, _req: &Request, parent: INodeNo, name: &OsStr, new_parent: INodeNo, new_name: &OsStr, flags: RenameFlags, reply: ReplyEmpty) {
        if flags.intersects(RenameFlags::RENAME_EXCHANGE | RenameFlags::RENAME_WHITEOUT) {
            return reply.error(FuseErrno::EINVAL);
        }
        let no_replace = flags.contains(RenameFlags::RENAME_NOREPLACE);
        let (core, name, new_name) = (self.core.clone(), name_of(name), name_of(new_name));
        self.spawn(async move {
            let result = match (name, new_name) {
                (Ok(name), Ok(new_name)) => core.rename(parent.0, &name, new_parent.0, &new_name, no_replace).await,
                (Err(errno), _) | (_, Err(errno)) => Err(errno),
            };
            reply_empty(reply, result);
        });
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        let core = self.core.clone();
        self.spawn(async move {
            match core.open(ino.0, OpenMode::from_flags(flags.0)).await {
                Ok(opened) => reply.opened(FileHandle(opened.fh), fopen_flags(&opened)),
                Err(errno) => reply.error(fuse_errno(errno)),
            }
        });
    }

    fn create(&self, _req: &Request, parent: INodeNo, name: &OsStr, _mode: u32, _umask: u32, flags: i32, reply: ReplyCreate) {
        let (core, name) = (self.core.clone(), name_of(name));
        let mode = OpenMode { write: true, ..OpenMode::from_flags(flags) };
        self.spawn(async move {
            let result = match name {
                Ok(name) => core.create(parent.0, &name, mode).await,
                Err(errno) => Err(errno),
            };
            match result {
                Ok((entry, opened)) => reply.created(
                    &entry.ttl,
                    &file_attr(&entry.attr),
                    Generation(0),
                    FileHandle(opened.fh),
                    fopen_flags(&opened),
                ),
                Err(errno) => reply.error(fuse_errno(errno)),
            }
        });
    }

    fn read(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, offset: u64, size: u32, _flags: OpenFlags, _lock: Option<LockOwner>, reply: ReplyData) {
        let core = self.core.clone();
        self.spawn(async move {
            match core.read(fh.0, offset, size).await {
                Ok(bytes) => reply.data(&bytes),
                Err(errno) => reply.error(fuse_errno(errno)),
            }
        });
    }

    fn write(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, offset: u64, data: &[u8], _write_flags: WriteFlags, _flags: OpenFlags, _lock: Option<LockOwner>, reply: ReplyWrite) {
        let (core, data) = (self.core.clone(), Bytes::copy_from_slice(data));
        self.spawn(async move {
            match core.write(fh.0, offset, data).await {
                Ok(written) => reply.written(written),
                Err(errno) => reply.error(fuse_errno(errno)),
            }
        });
    }

    fn flush(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _lock: LockOwner, reply: ReplyEmpty) {
        let core = self.core.clone();
        self.spawn(async move { reply_empty(reply, core.flush(fh.0).await) });
    }

    fn fsync(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _datasync: bool, reply: ReplyEmpty) {
        let core = self.core.clone();
        self.spawn(async move { reply_empty(reply, core.fsync(fh.0).await) });
    }

    fn release(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _flags: OpenFlags, _lock: Option<LockOwner>, _flush: bool, reply: ReplyEmpty) {
        let core = self.core.clone();
        self.spawn(async move {
            core.release(fh.0).await;
            reply.ok();
        });
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let core = self.core.clone();
        self.spawn(async move {
            match core.opendir(ino.0).await {
                Ok(fh) => reply.opened(FileHandle(fh), FopenFlags::empty()),
                Err(errno) => reply.error(fuse_errno(errno)),
            }
        });
    }

    fn readdir(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        match self.core.readdir(fh.0, offset) {
            Ok(items) => {
                for item in items {
                    let kind = file_attr(&item.attr).kind;
                    if reply.add(INodeNo(item.attr.ino), item.offset, kind, &item.name) {
                        break;
                    }
                }
                reply.ok();
            }
            Err(errno) => reply.error(fuse_errno(errno)),
        }
    }

    fn readdirplus(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, offset: u64, mut reply: ReplyDirectoryPlus) {
        let ttl = self.core.attr_ttl();
        match self.core.readdir(fh.0, offset) {
            Ok(items) => {
                for item in items {
                    if reply.add(INodeNo(item.attr.ino), item.offset, &item.name, &ttl, &file_attr(&item.attr), Generation(0)) {
                        break;
                    }
                }
                reply.ok();
            }
            Err(errno) => reply.error(fuse_errno(errno)),
        }
    }

    fn releasedir(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _flags: OpenFlags, reply: ReplyEmpty) {
        self.core.releasedir(fh.0);
        reply.ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_and_the_filesystem_can_move_to_tasks() {
        fn assert_send<T: Send + 'static>() {}
        assert_send::<ReplyEntry>();
        assert_send::<ReplyAttr>();
        assert_send::<ReplyData>();
        assert_send::<ReplyEmpty>();
        assert_send::<ReplyOpen>();
        assert_send::<ReplyCreate>();
        assert_send::<ReplyWrite>();
        fn assert_filesystem<T: Filesystem>() {}
        assert_filesystem::<Mindmount>();
    }

    #[test]
    fn attributes_convert() {
        let attr = Attr { ino: 42, kind: Kind::Dir, size: 0, mtime: std::time::UNIX_EPOCH, perm: 0o555, uid: 1000, gid: 1000 };
        let converted = file_attr(&attr);
        assert_eq!((converted.ino, converted.kind, converted.perm, converted.nlink), (INodeNo(42), FileType::Directory, 0o555, 2));
    }

    #[test]
    fn open_flags_carry_cache_decisions() {
        let opened = Opened { fh: 1, keep_cache: true, direct_io: false };
        assert_eq!(fopen_flags(&opened), FopenFlags::FOPEN_KEEP_CACHE);
    }
}
```

> fuser 0.18's exact parameter types for `setattr` (`_flags`) and `create` (`flags: i32`)
> are as in `src/lib.rs` of fuser 0.18.0 (`Filesystem` trait). If a signature differs,
> follow the trait — the bodies stay the same.

Add `pub fn attr_ttl(&self) -> std::time::Duration { self.inner.config.attr_ttl }` to `MountCore`.

- [ ] **Step 2: The runner**

`crates/mindmount-mount/src/runner.rs`:

```rust
//! Linux only: mounts a `MountCore` with fuser and runs until SIGTERM/SIGINT or unmount.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use mindmount_client::Client;
use fuser::{MountOption, SessionACL};
use tokio::signal::unix::{SignalKind, signal};

use crate::adapter::{Mindmount, FuseNotifier};
use crate::config::MountConfig;
use crate::core::MountCore;

const FSNAME: &str = "mindmount";
/// Requests are dispatched to tokio at once, so one kernel-reading thread is enough.
const FUSE_LOOP_THREADS: usize = 1;

/// The calling process's user and group (the default owner shown for entries).
pub fn process_owner() -> (u32, u32) {
    // SAFETY: getuid/getgid cannot fail and have no preconditions.
    unsafe { (libc::getuid(), libc::getgid()) }
}

/// Mounts and blocks until a signal or an external unmount, then flushes dirty buffers.
/// Must be called outside any tokio runtime (it creates its own).
pub fn run(mountpoint: &Path, config: MountConfig, client: Client) -> io::Result<()> {
    clear_stale_mount(mountpoint)?;
    std::fs::create_dir_all(mountpoint)?;
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().thread_name("mindmount-mount").build()?;
    let slot = Arc::new(OnceLock::new());
    let deadline = config.shutdown_flush_deadline;
    let read_only = config.read_only;
    let core = {
        let _context = runtime.enter();
        MountCore::new(config, client, Arc::new(FuseNotifier(slot.clone())))?
    };

    let mut options = fuser::Config::default();
    options.mount_options = vec![
        MountOption::FSName(FSNAME.into()),
        MountOption::Subtype(FSNAME.into()),
        MountOption::AutoUnmount,
        MountOption::DefaultPermissions,
        MountOption::NoSuid,
        MountOption::NoDev,
    ];
    if read_only {
        options.mount_options.push(MountOption::RO);
    }
    options.acl = SessionACL::All; // allow_other: the workload runs as another user
    options.n_threads = Some(FUSE_LOOP_THREADS);

    let mut session = fuser::Session::new(Mindmount::new(core.clone(), runtime.handle().clone()), mountpoint, &options)?;
    let _ = slot.set(session.notifier());
    let mut unmounter = session.unmount_callable();
    let (done_sender, done) = tokio::sync::oneshot::channel::<()>();
    let fuse_loop = std::thread::Builder::new().name("mindmount-fuse".into()).spawn(move || {
        let result = session.run();
        let _ = done_sender.send(());
        result
    })?;
    tracing::info!(mountpoint = %mountpoint.display(), "mounted");

    let signalled = runtime.block_on(async {
        tokio::select! {
            () = termination() => true,
            _ = done => false,
        }
    });
    let report = runtime.block_on(core.shutdown(deadline));
    tracing::info!(saved = report.saved, failed = report.failed.len(), "flushed dirty buffers");
    if signalled {
        unmounter.unmount()?;
    }
    fuse_loop.join().map_err(|_| io::Error::other("the FUSE loop panicked"))?
}

async fn termination() {
    let (Ok(mut term), Ok(mut interrupt)) = (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = interrupt.recv() => {}
    }
}

/// A previous mount process died: its mount point answers ENOTCONN. Detach it lazily
/// (root), or ask `fusermount3 -u -z` (non-root).
fn clear_stale_mount(mountpoint: &Path) -> io::Result<()> {
    match std::fs::metadata(mountpoint) {
        Err(error) if error.raw_os_error() == Some(libc::ENOTCONN) => {
            tracing::warn!(mountpoint = %mountpoint.display(), "clearing a stale mount");
            let path = CString::new(mountpoint.as_os_str().as_bytes())?;
            // SAFETY: `path` is a valid NUL-terminated string for the duration of the call.
            if unsafe { libc::umount2(path.as_ptr(), libc::MNT_DETACH) } != 0 {
                let status = std::process::Command::new("fusermount3").args(["-u", "-z"]).arg(mountpoint).status()?;
                if !status.success() {
                    return Err(io::Error::other(format!("could not clear the stale mount at {}", mountpoint.display())));
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}
```

`src/lib.rs`: uncomment the two Linux modules.

- [ ] **Step 3: The CLI command**

```bash
cargo add -p mindmount-cli --path crates/mindmount-mount --optional
cargo add -p mindmount-cli toml
```

In `crates/mindmount-cli/Cargo.toml` add:

```toml
[features]
# Linux only: `mindmount mount` (FUSE).
mount = ["dep:mindmount-mount"]
```

In `commands.rs`, add `global = true` to the three `Connection` arguments so
`mindmount mount /mnt --server URL` works.

`crates/mindmount-cli/src/mount.rs`:

```rust
use std::path::PathBuf;
use std::time::Duration;

use mindmount_client::{Auth, Client, ClientConfig, RetryPolicy};
use mindmount_mount::{MountConfig, MountSettings};
use mindmount_proto::path::FsPath;
use anyhow::Context;

use crate::commands::Connection;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const STALL_TIMEOUT: Duration = Duration::from_secs(10);
const MIN_UPLOAD_BYTES_PER_SEC: u64 = 1024 * 1024;
const RETRY_DELAYS_MS: [u64; 3] = [100, 400, 1600];
const DEFAULT_CACHE_DIR: &str = "/var/cache/mindmount";

#[derive(clap::Args)]
pub struct MountArgs {
    /// Where to mount (created if missing).
    pub mountpoint: PathBuf,
    /// The server path shown at the mount point.
    #[arg(long, default_value = "/")]
    pub root: String,
    /// Refuse every write locally.
    #[arg(long)]
    pub read_only: bool,
    /// JWT file, re-read when it changes and after a 401.
    #[arg(long, env = "MINDMOUNT_TOKEN_FILE")]
    pub token_file: Option<PathBuf>,
    /// Owner shown for every entry (the workload's user); defaults to this process's user.
    #[arg(long)]
    pub uid: Option<u32>,
    #[arg(long)]
    pub gid: Option<u32>,
    /// Parent of this mount's own work folder (content cache, write buffers). Several mounts
    /// may share it; only folders created by mindmount mounts are ever removed.
    #[arg(long, default_value = DEFAULT_CACHE_DIR)]
    pub cache_dir: PathBuf,
    /// TOML tuning file (README "Mount settings").
    #[arg(long)]
    pub config: Option<PathBuf>,
}

/// Runs on its own thread: the runner builds its own tokio runtime.
pub fn run(connection: &Connection, args: MountArgs) -> anyhow::Result<()> {
    let root = FsPath::parse(&args.root).map_err(|e| anyhow::anyhow!("--root: {e}"))?;
    let (process_uid, process_gid) = mindmount_mount::runner::process_owner();
    let mut config = MountConfig::new(
        root,
        args.cache_dir,
        args.uid.unwrap_or(process_uid),
        args.gid.unwrap_or(process_gid),
    );
    config.read_only = args.read_only;
    config.server_label = connection.server.clone();
    config.token_file = args.token_file.clone();
    if let Some(path) = &args.config {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let settings: MountSettings = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        config.apply(settings).map_err(anyhow::Error::msg)?;
    }
    let auth = match (&args.token_file, &connection.token) {
        (Some(file), _) => Auth::TokenFile(file.clone()),
        (None, Some(token)) => Auth::Bearer(token.clone()),
        (None, None) => Auth::Open { tenant: connection.tenant.clone(), principal: None, groups: vec![], scope: None },
    };
    let client_config = ClientConfig {
        request_timeout: REQUEST_TIMEOUT,
        connect_timeout: CONNECT_TIMEOUT,
        stall_timeout: STALL_TIMEOUT,
        min_upload_bytes_per_sec: MIN_UPLOAD_BYTES_PER_SEC,
        retry: RetryPolicy { attempts: 3, delays: RETRY_DELAYS_MS.map(Duration::from_millis).to_vec() },
    };
    let client = Client::with_config(connection.server.clone(), auth, client_config);
    mindmount_mount::runner::run(&args.mountpoint, config, client).context("mount")
}
```

In `main.rs`:

```rust
#[cfg(all(feature = "mount", target_os = "linux"))]
mod mount;
```

add the variant

```rust
    /// Mount a server folder as a local folder (Linux, FUSE).
    #[cfg(all(feature = "mount", target_os = "linux"))]
    Mount(mount::MountArgs),
```

and the arm in `run` (the runner needs a thread outside the tokio runtime):

```rust
        #[cfg(all(feature = "mount", target_os = "linux"))]
        Command::Mount(args) => {
            let connection = cli.connection;
            std::thread::spawn(move || mount::run(&connection, args))
                .join()
                .map_err(|_| anyhow::anyhow!("the mount thread panicked"))?
        }
```

(`Connection` must be movable: derive nothing new — it is a plain struct of `String`s and
`Option<String>`; if `cli.connection` was borrowed earlier in `run`, destructure `cli` first.)

- [ ] **Step 4: The Linux check script**

`docker/dev/linux-check.sh`:

```bash
#!/usr/bin/env bash
# Lints and unit-tests the Linux-only mount code (adapter, runner, `mindmount mount`) in a
# Linux container, so macOS hosts never build for Linux natively. Build caches live in two
# named Docker volumes; remove them with:
#   docker volume rm mindmount-linux-target mindmount-linux-registry
set -euo pipefail
workspace="$(cd "$(dirname "$0")/../.." && pwd)"
docker run --rm \
  -v "$workspace":/src:ro \
  -v mindmount-linux-target:/target \
  -v mindmount-linux-registry:/usr/local/cargo/registry \
  -e CARGO_TARGET_DIR=/target \
  -w /src \
  rust:1-bookworm \
  bash -c 'rustup component add clippy >/dev/null &&
    cargo clippy --locked --workspace --all-targets --features mindmount-cli/mount -- -D warnings &&
    cargo test --locked -p mindmount-mount --lib &&
    cargo test --locked -p mindmount-cli --features mount --bin mindmount'
```

`chmod +x docker/dev/linux-check.sh`.

- [ ] **Step 5: Run everything**

```bash
cargo fmt --all && cargo clippy --all-targets -- -D warnings   # host (macOS: core only)
cargo test -p mindmount-mount -p mindmount-cli                    # host
docker/dev/linux-check.sh                                       # Linux-only code
```

Expected: all PASS; `linux-check.sh` runs the 3 adapter tests and the CLI definition test
with the `mount` feature. On a Linux host the plain `cargo clippy --all-targets --features
mindmount-cli/mount` also works.

- [ ] **Step 6: Commit**

```bash
git add crates/mindmount-mount crates/mindmount-cli docker/dev Cargo.lock
git commit -m "feat(mindmount): fuser adapter, mount runner and the mindmount mount command

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 13: Docker delivery, the sidecar example and the README

**Files:**
- Create: `docker/mount/Dockerfile`, `docker/mount/compose.example.yml`,
  `docker/mount/cleanup-share.sh`
- Modify: `README.md` (sections "Mount", "Mount settings", "Running the mount as a
  sidecar", "Kubernetes", "Mount limitations")

**Interfaces:**
- Consumes: `mindmount mount` (Task 12).
- Produces: the `mindmount-mount` image recipe; the shared-folder layout reused by Task 14
  (a host directory `${MINDMOUNT_SHARE_DIR}` bind-mounted with `rshared` into the mount
  container and `rslave` into workloads).

**Why a bind with propagation, not a named volume:** the spike showed a named volume
happens to work on Docker Desktop, but a FUSE mount made inside one container only reaches
another container through a bind whose source is on a shared mount, with `rshared` on the
sidecar and `rslave` on the workload. On Docker Desktop the source must live inside the
Linux VM under `/var/lib/docker/…` (other VM paths are not shared); on Linux hosts any path
under `/` works. `MINDMOUNT_SHARE_DIR` defaults to `/var/lib/docker/mindmount-share`, which
works on both.

- [ ] **Step 1: The image**

`docker/mount/Dockerfile`:

```dockerfile
# syntax=docker/dockerfile:1.7
# Build context: apps/mindmount. The Rust build runs here, never on the host.
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,id=mindmount-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=mindmount-mount-target,target=/src/target \
    cargo build --locked --release -p mindmount-cli --features mount \
 && cp target/release/mindmount /mindmount

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates fuse3 \
 && rm -rf /var/lib/apt/lists/* \
 && echo user_allow_other >> /etc/fuse.conf
COPY --from=build /mindmount /usr/local/bin/mindmount
ENTRYPOINT ["mindmount"]
CMD ["mount", "/shared/fs"]
```

(`.dockerignore` already drops `target/`.)

- [ ] **Step 2: The example compose**

`docker/mount/compose.example.yml`:

```yaml
# A sidecar mount shared with an unprivileged workload. Run from apps/mindmount:
#   docker compose -f docker/mount/compose.example.yml up -d --build
#   docker compose -f docker/mount/compose.example.yml exec workload ls -l /workspace/fs
#   docker compose -f docker/mount/compose.example.yml down -v
name: mindmount-mount-example

x-share: &share_dir ${MINDMOUNT_SHARE_DIR:-/var/lib/docker/mindmount-share}/example

services:
  postgres:
    image: postgres:16-alpine
    environment: { POSTGRES_PASSWORD: postgres, POSTGRES_DB: mindmount }
    healthcheck: { test: ["CMD", "pg_isready", "-U", "postgres"], interval: 2s, retries: 30 }

  s3:
    image: adobe/s3mock:4.7.0
    environment:
      initialBuckets: mindmount
      JAVA_TOOL_OPTIONS: -Xmx192m -XX:MaxMetaspaceSize=128m

  migrate:
    build: { context: ../.., dockerfile: Dockerfile }
    command: ["migrate"]
    environment:
      MINDMOUNT_MIGRATE_DATABASE_URL: postgres://postgres:postgres@postgres:5432/mindmount
    depends_on: { postgres: { condition: service_healthy } }

  mindmount:
    build: { context: ../.., dockerfile: Dockerfile }
    environment:
      MINDMOUNT_AUTH_MODE: none
      MINDMOUNT_DATABASE_URL: postgres://postgres:postgres@postgres:5432/mindmount
      MINDMOUNT_BLOBS__BACKEND: s3
      MINDMOUNT_BLOBS__BUCKET: mindmount
      MINDMOUNT_BLOBS__ENDPOINT: http://s3:9090
      MINDMOUNT_BLOBS__FORCE_PATH_STYLE: "true"
      AWS_ACCESS_KEY_ID: dev
      AWS_SECRET_ACCESS_KEY: dev
      AWS_REGION: us-east-1
    depends_on:
      migrate: { condition: service_completed_successfully }
      s3: { condition: service_started }

  mount:
    build: { context: ../.., dockerfile: docker/mount/Dockerfile }
    command: ["mount", "/shared/fs", "--uid", "1000", "--gid", "1000"]
    environment:
      MINDMOUNT_SERVER: http://mindmount:7070
      MINDMOUNT_TENANT: default
    devices: ["/dev/fuse"]
    cap_add: ["SYS_ADMIN"]
    security_opt: ["apparmor:unconfined"]
    volumes:
      - type: bind
        source: *share_dir
        target: /shared
        bind: { propagation: rshared, create_host_path: true }
    healthcheck:
      test: ["CMD", "cat", "/shared/fs/.mindmount/status"]
      interval: 2s
      retries: 30
    stop_grace_period: 30s
    depends_on: { mindmount: { condition: service_started } }

  workload:
    image: debian:bookworm-slim
    user: "1000:1000"
    command: ["sleep", "infinity"]
    volumes:
      - type: bind
        source: *share_dir
        target: /workspace
        bind: { propagation: rslave, create_host_path: true }
    depends_on: { mount: { condition: service_healthy } }
```

`docker/mount/cleanup-share.sh` (for a sidecar that died without unmounting; the spike saw
its dead mount block `down -v`):

```bash
#!/usr/bin/env bash
# Lazily unmounts a dead mindmount mount left in a share directory and removes the directory.
# Usage: docker/mount/cleanup-share.sh /var/lib/docker/mindmount-share/example
set -euo pipefail
share="$1"
docker run --rm --privileged -v "$share:/share:rshared" debian:bookworm-slim \
  sh -c 'for m in /share/*/; do umount -l "$m" 2>/dev/null || true; done; umount -l /share/fs 2>/dev/null || true'
docker run --rm --privileged -v "$(dirname "$share"):/parent" debian:bookworm-slim \
  rm -rf "/parent/$(basename "$share")"
```

- [ ] **Step 3: Try it (containers only — never mount on the host)**

```bash
docker compose -f docker/mount/compose.example.yml up -d --build
docker compose -f docker/mount/compose.example.yml exec workload sh -c \
  'echo hello > /workspace/fs/hello.txt && cat /workspace/fs/hello.txt && ls -l /workspace/fs && cat /workspace/fs/.mindmount/status'
docker compose -f docker/mount/compose.example.yml exec mount mindmount --server http://mindmount:7070 cat /hello.txt
docker compose -f docker/mount/compose.example.yml down -v
docker/mount/cleanup-share.sh "${MINDMOUNT_SHARE_DIR:-/var/lib/docker/mindmount-share}/example"
docker image rm mindmount-mount-example-mount mindmount-mount-example-mindmount mindmount-mount-example-migrate
```

Expected: `hello` printed twice (through the workload's view and through the API);
`ls -l` shows `hello.txt` owned by `1000 1000` with mode `-rw-r--r--`; the status shows
`reachable: yes`. `down -v` succeeds (the mount unmounts on SIGTERM).

- [ ] **Step 4: README**

Add these sections to `apps/mindmount/README.md` (after the CLI section), with this content:

- **Mount** — what `mindmount mount` is (Linux, FUSE, built with `--features mount`), the
  command line from Task 12 with one line per flag, and the behaviour summary from the
  spec: 1 s freshness; ETag-validated page cache; ranged reads above 8 MiB; saves on
  `close`/`fsync` only, conditional on the base ETag; a lost save returns `ESTALE` and is
  listed in `/.mindmount/errors`; `cat a > b` uploads twice; `>>` sends only new bytes;
  empty folders exist only in the mount until a file is written inside; links are
  symlinks and cannot be created through the mount; no executable bits (run scripts with
  their interpreter); rejected names (the default list) return `EPERM` — install
  dependencies outside the mount; within one mount a reader sees unsaved writes; a save
  whose response was lost is retried with the same idempotency key on the next
  `close`/`fsync`; `--cache-dir` is a parent folder several mounts may share — each mount
  works only inside its own locked `mount-<random>/` folder and removes only crashed mounts'
  marked folders, never anything else.
- **Mount settings** — the `--config` TOML keys (`attr_ttl_ms`, `negative_ttl_ms`,
  `metadata_freshness_ms`, `cache_capacity_bytes`, `whole_file_max_bytes`,
  `range_chunk_bytes`, `max_in_flight`, `shutdown_flush_deadline_secs`, `rejected_names`)
  with their defaults, and that a TTL of 0 is refused.
- **Running the mount as a sidecar** — the compose example above, the
  `rshared`/`rslave` rule, the Docker Desktop `/var/lib/docker/…` rule, `--uid/--gid` set
  to the workload's user, `allow_other`, health checks on `/.mindmount/status` (an empty
  folder means the sidecar is gone), and `cleanup-share.sh`.
- **Kubernetes** — this pod snippet and the notes below it:

```yaml
spec:
  initContainers:
    - name: mindmount-mount            # native sidecar (Kubernetes 1.29+)
      image: mindmount-mount:latest
      restartPolicy: Always
      args: ["mount", "/shared/fs", "--uid", "1000", "--gid", "1000",
             "--token-file", "/var/run/mindmount/token"]
      env: [{ name: MINDMOUNT_SERVER, value: "http://mindmount:7070" }]
      securityContext: { privileged: true }   # required by Bidirectional propagation
      volumeMounts:
        - { name: fs, mountPath: /shared, mountPropagation: Bidirectional }
        - { name: token, mountPath: /var/run/mindmount, readOnly: true }
      startupProbe:
        exec: { command: ["cat", "/shared/fs/.mindmount/status"] }
        periodSeconds: 1
        failureThreshold: 30
  containers:
    - name: sandbox
      securityContext: { runAsUser: 1000, runAsGroup: 1000 }
      volumeMounts:
        - { name: fs, mountPath: /workspace, mountPropagation: HostToContainer }
  volumes:
    - { name: fs, emptyDir: {} }
    - { name: token, secret: { secretName: mindmount-token } }
```

  Notes: the sandbox has no token and no privileges; whoever writes the token file is the
  integration's job; after a sidecar restart the runner lazily unmounts the stale mount;
  gVisor/Kata runtimes may not propagate mounts (verify per runtime); a node-level driver
  could hand the sidecar an open `/dev/fuse` descriptor (fuser's `Session::from_fd`) to drop
  `privileged` — feasible, not built.
- **Mount limitations** — Ctrl-C does not interrupt a hung request (fuser 0.18 does not
  handle `FUSE_INTERRUPT`; the request ends at its timeout, `SIGKILL` works at once);
  writable shared `mmap` is "not yet verified" here, and Task 14's mmap investigation step
  replaces this phrase with its measured result; hard links, symlink
  creation, special files, owners and modes are not supported; a mount does not tell its
  processes apart for conflicts (one mount, one actor).

- [ ] **Step 5: Commit**

```bash
chmod +x docker/mount/cleanup-share.sh
git add docker/mount README.md
git commit -m "feat(mindmount): mount image, sidecar compose example and README

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 14: The real-mount e2e suite (Docker only)

**Files:**
- Create: `docker/mount-e2e/compose.yml`, `docker/mount-e2e/toxiproxy.json`,
  `docker/mount-e2e/runner.Dockerfile`, `docker/mount-e2e/run.sh`,
  `docker/mount-e2e/known-pjdfstest-failures.txt`,
  `docker/mount-e2e/tests/{conftest.py, test_behaviour.py, test_two_mounts.py, test_failures.py, test_suites.py}`
- Modify: `README.md` ("Mount limitations": the `mmap` result)

**Interfaces:**
- Consumes: the image and share layout from Task 13.
- Produces: `docker/mount-e2e/run.sh` (exit 0 = all green), used by Task 15 and CI.

Layout: one compose project `mindmount-mount-e2e`, its own Postgres and s3mock, the server,
toxiproxy in front of the server, three mounts and a test runner:

| Service | Server URL | Mount point | Notes |
|---|---|---|---|
| `mount-a` | `http://toxiproxy:17070` | `/share/a/fs` | failures are injected here |
| `mount-b` | `http://mindmount:7070` | `/share/b/fs` | the "other mount" |
| `mount-ro` | `http://mindmount:7070` | `/share/ro/fs` | `--read-only` |
| `runner` | — | sees all three under `/share` (`rslave`) | Python + pytest, vim-tiny, fsx, pjdfstest |

All mounts use `--uid 1000 --gid 1000`. The runner runs tests as root and switches to uid
1000/2000 with `setpriv` where the test is about users.

- [ ] **Step 1: Compose, toxiproxy and the runner image**

`docker/mount-e2e/toxiproxy.json`:

```json
[{ "name": "mindmount", "listen": "0.0.0.0:17070", "upstream": "mindmount:7070", "enabled": true }]
```

`docker/mount-e2e/compose.yml`:

```yaml
name: mindmount-mount-e2e

x-share: &share ${MINDMOUNT_SHARE_DIR:-/var/lib/docker/mindmount-share}/e2e
x-mount: &mount
  build: { context: ../.., dockerfile: docker/mount/Dockerfile }
  environment: { MINDMOUNT_TENANT: default }
  devices: ["/dev/fuse"]
  cap_add: ["SYS_ADMIN"]
  security_opt: ["apparmor:unconfined"]
  stop_grace_period: 30s
  volumes:
    - type: bind
      source: *share
      target: /share
      bind: { propagation: rshared, create_host_path: true }

services:
  postgres:
    image: postgres:16-alpine
    environment: { POSTGRES_PASSWORD: postgres, POSTGRES_DB: mindmount }
    healthcheck: { test: ["CMD", "pg_isready", "-U", "postgres"], interval: 2s, retries: 30 }
  s3:
    image: adobe/s3mock:4.7.0
    environment: { initialBuckets: mindmount, JAVA_TOOL_OPTIONS: "-Xmx192m -XX:MaxMetaspaceSize=128m" }
  migrate:
    build: { context: ../.., dockerfile: Dockerfile }
    command: ["migrate"]
    environment: { MINDMOUNT_MIGRATE_DATABASE_URL: "postgres://postgres:postgres@postgres:5432/mindmount" }
    depends_on: { postgres: { condition: service_healthy } }
  mindmount:
    build: { context: ../.., dockerfile: Dockerfile }
    environment:
      MINDMOUNT_AUTH_MODE: none
      MINDMOUNT_DATABASE_URL: postgres://postgres:postgres@postgres:5432/mindmount
      MINDMOUNT_BLOBS__BACKEND: s3
      MINDMOUNT_BLOBS__BUCKET: mindmount
      MINDMOUNT_BLOBS__ENDPOINT: http://s3:9090
      MINDMOUNT_BLOBS__FORCE_PATH_STYLE: "true"
      AWS_ACCESS_KEY_ID: dev
      AWS_SECRET_ACCESS_KEY: dev
      AWS_REGION: us-east-1
    depends_on:
      migrate: { condition: service_completed_successfully }
      s3: { condition: service_started }
  toxiproxy:
    image: ghcr.io/shopify/toxiproxy:2.9.0
    command: ["-host=0.0.0.0", "-config=/toxiproxy.json"]
    volumes: ["./toxiproxy.json:/toxiproxy.json:ro"]
    depends_on: [mindmount]
  mount-a:
    <<: *mount
    command: ["--server", "http://toxiproxy:17070", "mount", "/share/a/fs", "--uid", "1000", "--gid", "1000"]
    healthcheck: { test: ["CMD", "cat", "/share/a/fs/.mindmount/status"], interval: 2s, retries: 60 }
    depends_on: [toxiproxy]
  mount-b:
    <<: *mount
    command: ["--server", "http://mindmount:7070", "mount", "/share/b/fs", "--uid", "1000", "--gid", "1000"]
    healthcheck: { test: ["CMD", "cat", "/share/b/fs/.mindmount/status"], interval: 2s, retries: 60 }
    depends_on: [mindmount]
  mount-ro:
    <<: *mount
    command: ["--server", "http://mindmount:7070", "mount", "/share/ro/fs", "--read-only", "--uid", "1000", "--gid", "1000"]
    healthcheck: { test: ["CMD", "cat", "/share/ro/fs/.mindmount/status"], interval: 2s, retries: 60 }
    depends_on: [mindmount]
  runner:
    build: { context: ., dockerfile: runner.Dockerfile }
    command: ["sleep", "infinity"]
    environment:
      MINDMOUNT_URL: http://mindmount:7070
      TOXIPROXY_URL: http://toxiproxy:8474
    volumes:
      - type: bind
        source: *share
        target: /share
        bind: { propagation: rslave, create_host_path: true }
      - ./tests:/tests:ro
      - ./known-pjdfstest-failures.txt:/known-pjdfstest-failures.txt:ro
    depends_on:
      mount-a: { condition: service_healthy }
      mount-b: { condition: service_healthy }
      mount-ro: { condition: service_healthy }
```

`docker/mount-e2e/runner.Dockerfile`:

```dockerfile
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates git build-essential autoconf automake libtool pkg-config perl \
      python3 python3-pytest vim-tiny procps util-linux coreutils findutils grep sed \
      xfslibs-dev uuid-dev libattr1-dev libacl1-dev libaio-dev libgdbm-dev \
  && rm -rf /var/lib/apt/lists/*
RUN git clone https://github.com/fleetfs/pjdfstest /opt/pjdfstest \
 && cd /opt/pjdfstest && git checkout d3beed6f5f15c204a8af3df2f518241931a42e94 \
 && autoreconf -ifs && ./configure && make pjdfstest
RUN git clone --depth 1 --branch fleetfs-xfs-v2026.03.20 https://github.com/fleetfs/fuse-xfstests /opt/xfstests \
 && cd /opt/xfstests && make \
 && cp ltp/fsx /usr/local/bin/fsx
```

- [ ] **Step 2: Shared test helpers**

`docker/mount-e2e/tests/conftest.py`:

```python
"""Helpers for the real-mount suite. Runs inside the runner container only."""
import json
import os
import re
import time
import urllib.request
import uuid

import pytest

API = os.environ["MINDMOUNT_URL"]
TOXIPROXY = os.environ["TOXIPROXY_URL"]
TENANT = "default"
MOUNT_A = "/share/a/fs"
MOUNT_B = "/share/b/fs"
MOUNT_RO = "/share/ro/fs"


def api(method, route, body=None, headers=None):
    data = body if isinstance(body, (bytes, type(None))) else json.dumps(body).encode()
    request = urllib.request.Request(f"{API}{route}", data=data, method=method)
    request.add_header("x-mindmount-tenant", TENANT)
    if body is not None and not isinstance(body, bytes):
        request.add_header("content-type", "application/json")
    for key, value in (headers or {}).items():
        request.add_header(key, value)
    with urllib.request.urlopen(request, timeout=60) as response:
        return response.status, response.read()


def put(path, content):
    data = content if isinstance(content, bytes) else content.encode()
    return api("PUT", f"/v1/files{path}", data)


def get(path):
    return api("GET", f"/v1/files{path}")[1]


def write_batch(items):
    for start in range(0, len(items), 1000):
        api("POST", "/v1/write-batch", {"items": items[start:start + 1000]})


def requests_of(mount):
    """The mount's request counters from its status file."""
    with open(f"{mount}/.mindmount/status") as status:
        line = next(l for l in status if l.startswith("requests:"))
    return {k: int(v) for k, v in re.findall(r"(\w+)=(\d+)", line)}


def delta(before, after):
    return {k: after[k] - before.get(k, 0) for k in after}


def toxiproxy(method, route, body=None):
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(f"{TOXIPROXY}{route}", data=data, method=method)
    request.add_header("content-type", "application/json")
    with urllib.request.urlopen(request, timeout=10) as response:
        return response.read()


@pytest.fixture
def folder():
    """A fresh server folder per test, so tests never share names."""
    return f"/e2e-{uuid.uuid4().hex[:12]}"


def wait_until(check, timeout=5.0, interval=0.02):
    started = time.monotonic()
    while time.monotonic() - started < timeout:
        if check():
            return time.monotonic() - started
        time.sleep(interval)
    raise AssertionError("condition not met in time")
```

- [ ] **Step 3: Behaviour tests**

`docker/mount-e2e/tests/test_behaviour.py`:

```python
import errno
import os
import stat
import subprocess
import tempfile

import pytest

from conftest import MOUNT_A, MOUNT_RO, api, delta, get, put, requests_of, write_batch


def sh(command):
    return subprocess.run(["sh", "-c", command], check=True, capture_output=True, text=True).stdout


def test_append_and_redirect(folder):
    path = f"{MOUNT_A}{folder}/f"
    os.makedirs(os.path.dirname(path))
    sh(f"echo a > {path}; echo b >> {path}")
    assert open(path).read() == "a\nb\n"
    assert get(f"{folder}/f") == b"a\nb\n"


def test_partial_overwrite(folder):
    put(f"{folder}/f", "abcd")
    sh(f"printf XY | dd of={MOUNT_A}{folder}/f bs=1 seek=1 conv=notrunc status=none")
    assert get(f"{folder}/f") == b"aXYd"


def test_touch_and_truncate(folder):
    put(f"{folder}/keep", "x")
    sh(f"touch {MOUNT_A}{folder}/empty; : > {MOUNT_A}{folder}/keep")
    assert os.stat(f"{MOUNT_A}{folder}/empty").st_size == 0
    assert get(f"{folder}/empty") == b""
    assert get(f"{folder}/keep") == b""


def test_cat_into_a_new_file_costs_two_uploads(folder):
    put(f"{folder}/src", "content")
    before = requests_of(MOUNT_A)
    sh(f"cat {MOUNT_A}{folder}/src > {MOUNT_A}{folder}/dst")
    assert delta(before, requests_of(MOUNT_A))["put"] == 2
    assert get(f"{folder}/dst") == b"content"


def test_mkstemp_fchmod_replace(folder):
    put(f"{folder}/target", "old")
    directory = f"{MOUNT_A}{folder}"
    fd, temp = tempfile.mkstemp(dir=directory)
    os.fchmod(fd, 0o644)
    os.write(fd, b"new")
    os.close(fd)
    os.replace(temp, f"{directory}/target")
    assert get(f"{folder}/target") == b"new"
    assert sorted(os.listdir(directory)) == ["target"]


def test_editor_style_save_costs_at_most_five_requests(folder):
    put(f"{folder}/doc.md", "v1")
    target = f"{MOUNT_A}{folder}/doc.md"
    assert open(target).read() == "v1"
    before = requests_of(MOUNT_A)
    with open(f"{target}.tmp", "w") as temp:
        temp.write("v2")
        temp.flush()
        os.fsync(temp.fileno())
    os.rename(f"{target}.tmp", target)
    used = delta(before, requests_of(MOUNT_A))
    assert used["total"] <= 5, used
    assert get(f"{folder}/doc.md") == b"v2"


def test_sed_in_place(folder):
    put(f"{folder}/f", "hello world\n")
    sh(f"sed -i s/world/mount/ {MOUNT_A}{folder}/f")
    assert get(f"{folder}/f") == b"hello mount\n"


def test_vim_saves_despite_swap_files_being_rejected(folder):
    put(f"{folder}/notes.txt", "line\n")
    result = subprocess.run(
        ["vim", "-E", "-s", "-c", "normal Goadded", "-c", "wq", f"{MOUNT_A}{folder}/notes.txt"],
        capture_output=True, text=True, timeout=60,
    )
    assert result.returncode == 0, result.stderr
    assert get(f"{folder}/notes.txt") == b"line\nadded\n"


def test_openpyxl_style_truncating_write(folder):
    put(f"{folder}/book.xlsx", b"old" * 1000)
    with open(f"{MOUNT_A}{folder}/book.xlsx", "wb") as book:
        for chunk in range(100):
            book.write(bytes([chunk]) * 4096)
    assert get(f"{folder}/book.xlsx") == b"".join(bytes([c]) * 4096 for c in range(100))


def test_head_and_tail_of_a_large_file_fetch_about_one_chunk(folder):
    data = bytes(range(256)) * (50 * 1024 * 1024 // 256)
    put(f"{folder}/big.bin", data)
    path = f"{MOUNT_A}{folder}/big.bin"
    os.stat(path)
    before = requests_of(MOUNT_A)
    assert sh(f"head -c 100 {path} | od -An -tx1 | tr -d ' \\n'") == data[:100].hex()
    assert sh(f"tail -c 100 {path} | od -An -tx1 | tr -d ' \\n'") == data[-100:].hex()
    used = delta(before, requests_of(MOUNT_A))
    assert used["get"] == 0 and used["range"] <= 4, used


def test_twenty_thousand_entries_are_all_listed(folder):
    write_batch([{"path": f"{folder}/f{i:05}", "content": "x"} for i in range(20000)])
    assert len(os.listdir(f"{MOUNT_A}{folder}")) == 20000


def test_folder_move_rm_r_and_mkdir_p(folder):
    put(f"{folder}/d1/x/a", "a")
    sh(f"mv {MOUNT_A}{folder}/d1 {MOUNT_A}{folder}/d2")
    assert get(f"{folder}/d2/x/a") == b"a"
    sh(f"rm -r {MOUNT_A}{folder}/d2")
    assert not os.path.exists(f"{MOUNT_A}{folder}/d2")
    sh(f"mkdir -p {MOUNT_A}{folder}/p/q && echo z > {MOUNT_A}{folder}/p/q/z")
    assert get(f"{folder}/p/q/z") == b"z\n"


def test_dependency_folders_are_rejected(folder):
    os.makedirs(f"{MOUNT_A}{folder}")
    with pytest.raises(PermissionError) as raised:
        os.mkdir(f"{MOUNT_A}{folder}/node_modules")
    assert raised.value.errno == errno.EPERM


def test_read_only_mount_shows_read_only_modes(folder):
    put(f"{folder}/f", "x")
    mode = os.stat(f"{MOUNT_RO}{folder}/f").st_mode
    assert stat.S_IMODE(mode) == 0o444
    with pytest.raises(OSError) as raised:
        open(f"{MOUNT_RO}{folder}/f", "w")
    assert raised.value.errno in (errno.EROFS, errno.EACCES)


def test_links_are_symlinks(folder):
    put(f"{folder}/docs/a.md", "x")
    api("POST", "/v1/links", {"path": f"{folder}/l", "target": f"{folder}/docs", "traverse": False})
    assert os.readlink(f"{MOUNT_A}{folder}/l") == "docs"
    assert open(f"{MOUNT_A}{folder}/l/a.md").read() == "x"
    with pytest.raises(PermissionError):
        os.symlink("docs", f"{MOUNT_A}{folder}/l2")


def test_the_workload_user_owns_entries_and_others_cannot_write(folder):
    put(f"{folder}/f", "x")
    path = f"{MOUNT_A}{folder}/f"
    assert os.stat(path).st_uid == 1000
    owner = subprocess.run(["setpriv", "--reuid", "1000", "--regid", "1000", "--clear-groups",
                            "sh", "-c", f"echo mine > {path}"], capture_output=True)
    assert owner.returncode == 0, owner.stderr
    stranger = subprocess.run(["setpriv", "--reuid", "2000", "--regid", "2000", "--clear-groups",
                               "sh", "-c", f"echo theirs > {path}"], capture_output=True)
    assert stranger.returncode != 0
    assert get(f"{folder}/f") == b"mine\n"
```

- [ ] **Step 4: Two-mount and failure tests**

`docker/mount-e2e/tests/test_two_mounts.py`:

```python
import errno
import os
import threading

import pytest

from conftest import MOUNT_A, MOUNT_B, get, put, wait_until


def test_changes_from_one_mount_reach_the_other_within_a_second(folder):
    put(f"{folder}/f", "old")
    assert open(f"{MOUNT_B}{folder}/f").read() == "old"
    with open(f"{MOUNT_A}{folder}/f", "w") as f:
        f.write("new content")
    took = wait_until(lambda: open(f"{MOUNT_B}{folder}/f").read() == "new content", timeout=3)
    assert took <= 1.5
    with open(f"{MOUNT_A}{folder}/created", "w") as f:
        f.write("x")
    assert wait_until(lambda: "created" in os.listdir(f"{MOUNT_B}{folder}"), timeout=1) < 0.5


def test_readers_never_see_a_torn_file(folder):
    old, new = "short\n", "a much longer replacement line\n" * 50
    put(f"{folder}/f", old)
    seen, stop = set(), threading.Event()

    def reader():
        while not stop.is_set():
            seen.add(open(f"{MOUNT_B}{folder}/f").read())

    thread = threading.Thread(target=reader)
    thread.start()
    for _ in range(10):
        put(f"{folder}/f", new)
        put(f"{folder}/f", old)
    stop.set()
    thread.join()
    assert seen <= {old, new}, f"torn reads: {seen - {old, new}}"


def test_a_lost_save_is_estale_and_logged(folder):
    put(f"{folder}/f", "v1")
    assert open(f"{MOUNT_B}{folder}/f").read() == "v1"
    with open(f"{MOUNT_A}{folder}/f", "w") as f:
        f.write("v2 from mount a")
    wait_until(lambda: get(f"{folder}/f") == b"v2 from mount a")
    import time
    time.sleep(1.1)
    with pytest.raises(OSError) as raised:
        with open(f"{MOUNT_B}{folder}/f", "w") as f:
            f.write("b's edit of v1")
    assert raised.value.errno == errno.ESTALE
    assert get(f"{folder}/f") == b"v2 from mount a"
    assert f"{folder}/f" in open(f"{MOUNT_B}/.mindmount/errors").read()


def test_a_remote_save_between_chunk_reads_is_estale(folder):
    put(f"{folder}/big.bin", b"a" * (20 * 1024 * 1024))
    with open(f"{MOUNT_B}{folder}/big.bin", "rb") as f:
        assert f.read(1024 * 1024) == b"a" * (1024 * 1024)
        put(f"{folder}/big.bin", b"b" * (20 * 1024 * 1024))
        f.seek(15 * 1024 * 1024)
        with pytest.raises(OSError) as raised:
            f.read(1024 * 1024)
        assert raised.value.errno == errno.ESTALE
```

`docker/mount-e2e/tests/test_failures.py` (mount A goes through toxiproxy):

```python
import errno
import os
import signal
import subprocess
import time

import pytest

from conftest import MOUNT_A, put, toxiproxy


@pytest.fixture
def proxy():
    yield
    toxiproxy("POST", "/proxies/mindmount", {"enabled": True})
    try:
        toxiproxy("DELETE", "/proxies/mindmount/toxics/hang")
    except Exception:
        pass


def test_a_stopped_server_fails_fast_and_the_mount_recovers(folder, proxy):
    put(f"{folder}/f", "x")
    toxiproxy("POST", "/proxies/mindmount", {"enabled": False})
    started = time.monotonic()
    with pytest.raises(OSError) as raised:
        os.stat(f"{MOUNT_A}{folder}/not-cached")
    assert raised.value.errno == errno.EIO
    assert time.monotonic() - started < 5  # three quick connection refusals with backoff
    assert "reachable: no" in open(f"{MOUNT_A}/.mindmount/status").read()
    toxiproxy("POST", "/proxies/mindmount", {"enabled": True})
    time.sleep(1.1)
    assert open(f"{MOUNT_A}{folder}/f").read() == "x"


def test_a_hung_server_times_out_and_ctrl_c_ends_at_the_timeout(folder, proxy):
    put(f"{folder}/f", "x")
    toxiproxy("POST", "/proxies/mindmount/toxics", {"name": "hang", "type": "timeout", "attributes": {"timeout": 0}})
    started = time.monotonic()
    with pytest.raises(OSError) as raised:
        os.stat(f"{MOUNT_A}{folder}/hung")
    took = time.monotonic() - started
    assert raised.value.errno == errno.ETIMEDOUT
    assert took < 40, took  # 3 attempts × 10 s + backoff
    # fuser 0.18 ignores FUSE_INTERRUPT: SIGINT ends the reader at the request timeout.
    reader = subprocess.Popen(["cat", f"{MOUNT_A}{folder}/hung2"])
    time.sleep(0.5)
    reader.send_signal(signal.SIGINT)
    assert reader.wait(timeout=45) != 0
    toxiproxy("DELETE", "/proxies/mindmount/toxics/hang")
    time.sleep(1.1)
    assert open(f"{MOUNT_A}{folder}/f").read() == "x"
```

- [ ] **Step 5: Standard suites and the `mmap` investigation**

`docker/mount-e2e/tests/test_suites.py`:

```python
import os
import re
import subprocess

import pytest

from conftest import MOUNT_A

PJDFSTEST_DIRS = ["open", "unlink", "rename", "mkdir", "rmdir", "truncate", "ftruncate"]


def test_fsx_without_mmap(folder):
    os.makedirs(f"{MOUNT_A}{folder}")
    result = subprocess.run(["fsx", "-N", "5000", "-S", "42", "-R", "-W", f"{MOUNT_A}{folder}/fsx.dat"],
                            capture_output=True, text=True, timeout=1800)
    assert result.returncode == 0, result.stdout[-4000:]


@pytest.mark.xfail(strict=False, reason="writable shared mmap without writeback cache: see Task 14 Step 5")
def test_fsx_with_mmap(folder):
    os.makedirs(f"{MOUNT_A}{folder}")
    result = subprocess.run(["fsx", "-N", "5000", "-S", "42", f"{MOUNT_A}{folder}/fsx.dat"],
                            capture_output=True, text=True, timeout=1800)
    assert result.returncode == 0, result.stdout[-4000:]


def test_pjdfstest_subset_has_no_unexpected_failures(folder):
    workdir = f"{MOUNT_A}{folder}"
    os.makedirs(workdir)
    tests = [f"/opt/pjdfstest/tests/{d}" for d in PJDFSTEST_DIRS]
    result = subprocess.run(["prove", "-r", *tests], cwd=workdir, capture_output=True, text=True, timeout=3600)
    failures = set()
    for test_file, numbers in re.findall(r"^(\S+\.t)\s+\(Wstat.*?\)\n\s+Failed tests?:\s+([\d, -]+)", result.stdout, re.M):
        for part in numbers.replace(" ", "").split(","):
            first, _, last = part.partition("-")
            for n in range(int(first), int(last or first) + 1):
                failures.add(f"{os.path.relpath(test_file, '/opt/pjdfstest/tests')}:{n}")
    known = {line.split("#")[0].strip() for line in open("/known-pjdfstest-failures.txt") if line.split("#")[0].strip()}
    unexpected = sorted(failures - known)
    assert not unexpected, "\n".join(unexpected) + "\n" + result.stdout[-4000:]
```

**Investigation (writable `mmap`, spec "Open questions"):** run `test_fsx_with_mmap` once.
- If it passes, remove its `xfail` marker and write in README "Mount limitations": "shared
  writable `mmap` works (fsx with mmap operations passes)".
- If it fails, keep the marker, and write in README: "shared writable `mmap` is not
  reliable: changes made through a shared mapping may not be uploaded; use `write(2)`".
  Record the failing fsx operation in the commit message.

**Baseline for pjdfstest:** the first run fails on features the mount does not support.
Write each failure into `docker/mount-e2e/known-pjdfstest-failures.txt` as
`<dir>/<file>.t:<n>  # <reason>`, where the reason is one of: `modes not stored`,
`owners not stored`, `hard links`, `special files`, `symlink creation`, `mount-wide owner`.
Any failure whose reason is not one of these is a bug: fix it in the core (with a core
test) rather than listing it. Commit the baseline with the reasons.

- [ ] **Step 6: The runner script**

`docker/mount-e2e/run.sh`:

```bash
#!/usr/bin/env bash
# The real-mount suite. Every mount lives in a container; nothing is mounted on the host.
# Usage (from apps/mindmount): docker/mount-e2e/run.sh [pytest args]
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
export MINDMOUNT_SHARE_DIR="${MINDMOUNT_SHARE_DIR:-/var/lib/docker/mindmount-share}"
compose=(docker compose -f "$here/compose.yml")

cleanup() {
  "${compose[@]}" down -v --remove-orphans || true
  "$here/../mount/cleanup-share.sh" "$MINDMOUNT_SHARE_DIR/e2e" || true
}
trap cleanup EXIT

"${compose[@]}" up -d --build --wait

echo "== pytest"
"${compose[@]}" exec -T runner pytest -q -p no:cacheprovider /tests "$@"

echo "== sidecar death is visible to the workload"
"${compose[@]}" kill -s SIGKILL mount-a
if "${compose[@]}" exec -T runner cat /share/a/fs/.mindmount/status >/dev/null 2>&1; then
  echo "FAIL: status still readable after the sidecar was killed" >&2
  exit 1
fi
echo "== a restarted sidecar clears the stale mount"
"${compose[@]}" up -d --wait mount-a
"${compose[@]}" exec -T runner cat /share/a/fs/.mindmount/status | grep -q "reachable: yes"
echo "e2e: all green"
```

`chmod +x docker/mount-e2e/run.sh`. (`--wait` needs Docker Compose 2.17+; it waits for
the health checks.)

- [ ] **Step 7: Run it, iterate until green**

Run (from `apps/mindmount`): `docker/mount-e2e/run.sh`
Expected: `e2e: all green`. Each failure is either a core bug (fix in the core with a core
test reproducing it, then re-run) or a pjdfstest baseline entry with a reason from the
allowed list. After the run: `docker image ls | grep mindmount-mount-e2e` and remove the
images (`docker image rm …`) unless you will run again soon; `docker builder prune`
only if `docker system df` shows the build cache above 10 GB.

- [ ] **Step 8: Commit**

```bash
git add docker/mount-e2e README.md crates/mindmount-mount
git commit -m "test(mindmount): real-mount e2e suite in Docker (probes, two mounts, failures, fsx, pjdfstest)

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 15: Smoothness benchmark and CI

**Files:**
- Create: `docker/mount-e2e/tests/bench.py`
- Modify: `docker/mount-e2e/run.sh` (`--bench` flag), `.github/workflows/mindmount.yml`
  (repository root), `README.md` (benchmark table)

**Interfaces:**
- Consumes: the e2e stack; the status file's request counters.
- Produces: `docker/mount-e2e/run.sh --bench`, printing a results table and failing when a
  target is missed (with `BENCH_ASSERT=0` it only reports).

- [ ] **Step 1: The benchmark**

`docker/mount-e2e/tests/bench.py` (mount B: direct to the server, no proxy):

```python
"""Smoothness benchmark (spec "Testing" §4). Run: python3 /tests/bench.py"""
import os
import subprocess
import sys
import time
import uuid

sys.path.insert(0, "/tests")
from conftest import MOUNT_B, delta, put, requests_of, write_batch  # noqa: E402

ASSERT = os.environ.get("BENCH_ASSERT", "1") == "1"
ROOT = f"/bench-{uuid.uuid4().hex[:8]}"
results = []


def measure(name, target_seconds, max_requests, action):
    before = requests_of(MOUNT_B)
    started = time.perf_counter()
    action()
    seconds = time.perf_counter() - started
    used = delta(before, requests_of(MOUNT_B))
    ok = (target_seconds is None or seconds <= target_seconds) and (max_requests is None or used["total"] <= max_requests)
    results.append((name, seconds, used["total"], target_seconds, max_requests, ok))


def run(command):
    subprocess.run(["sh", "-c", command], check=True, stdout=subprocess.DEVNULL)


def seed():
    write_batch([{"path": f"{ROOT}/big/f{i:05}.txt", "content": "x" * 200} for i in range(20000)])
    write_batch([
        {"path": f"{ROOT}/tree/{a}/{b}/{c}/f{n}.txt", "content": ("NEEDLE\n" if n == 0 else "") + "y" * 2000}
        for a in range(8) for b in range(8) for c in range(8) for n in range(10)
    ])
    put(f"{ROOT}/mixed/50mb.bin", os.urandom(50 * 1024 * 1024))
    put(f"{ROOT}/mixed/15mb.csv", b"1,2,3\n" * (15 * 1024 * 1024 // 6))
    put(f"{ROOT}/doc.md", "v1")


def main():
    seed()
    m = f"{MOUNT_B}{ROOT}"
    measure("ls -l, 20,000 entries", 1.0, 25, lambda: run(f"ls -l {m}/big > /dev/null"))
    measure("find, 5,120 files in 585 folders", 0.5, None, lambda: run(f"find {m}/tree -type f > /dev/null"))
    time.sleep(1.1)
    measure("first grep -r", 2.0, None, lambda: run(f"grep -r NEEDLE {m}/tree > /dev/null"))
    time.sleep(1.1)
    measure("repeat grep -r (list calls only)", 1.5, None, lambda: run(f"grep -r NEEDLE {m}/tree > /dev/null"))
    open(f"{m}/doc.md").read()

    def editor_save():
        with open(f"{m}/doc.md.tmp", "w") as f:
            f.write("v2")
            f.flush()
            os.fsync(f.fileno())
        os.rename(f"{m}/doc.md.tmp", f"{m}/doc.md")

    measure("editor-style save", None, 5, editor_save)
    measure("50 MB read, cold", 50 * 1024 * 1024 / (150 * 1024 * 1024), None, lambda: run(f"cat {m}/mixed/50mb.bin > /dev/null"))
    measure("50 MB read, repeat", None, 0, lambda: run(f"cat {m}/mixed/50mb.bin > /dev/null"))
    os.stat(f"{m}/doc.md")
    measure("stat of a cached entry", None, 0, lambda: os.stat(f"{m}/doc.md"))
    os.stat(f"{m}/mixed/15mb.csv")
    measure(">> append to a 15 MB file", None, 1, lambda: run(f"printf 'new,row\\n' >> {m}/mixed/15mb.csv"))

    print(f"{'operation':40} {'seconds':>8} {'requests':>9}  target")
    failed = False
    for name, seconds, requests, target, max_requests, ok in results:
        goal = " ".join(filter(None, [target and f"≤{target:.2f}s", max_requests is not None and f"≤{max_requests} req"]))
        print(f"{name:40} {seconds:8.3f} {requests:9}  {goal} {'ok' if ok else 'MISSED'}")
        failed |= not ok
    if failed and ASSERT:
        sys.exit(1)


if __name__ == "__main__":
    main()
```

Note: "repeat from cache, 0 requests" for the 50 MB file holds for a large (ranged) file
only while the chunk cache keeps every chunk; the default 1 GiB cache does.

- [ ] **Step 2: Wire `--bench` into `run.sh`**

Before the `pytest` step, add:

```bash
if [[ "${1:-}" == "--bench" ]]; then
  shift
  echo "== benchmark"
  "${compose[@]}" exec -T -e BENCH_ASSERT="${BENCH_ASSERT:-1}" runner python3 /tests/bench.py
fi
```

- [ ] **Step 3: Run the benchmark**

Run: `docker/mount-e2e/run.sh --bench`
Expected: every row `ok`. If a target is missed, profile with the request counts in the
table first (a request-count miss is a core bug; a time miss with the expected request
count is environment speed — record both numbers in the README table and say which
machine produced them). Do not loosen a target in code without recording why in the
README.

- [ ] **Step 4: CI**

In `.github/workflows/mindmount.yml`, in the existing `check` job (Linux), after `Clippy`:

```yaml
      - name: Clippy (mount feature)
        run: cargo clippy --all-targets --features mindmount-cli/mount -- -D warnings
```

(`cargo test --workspace` already runs the mount core tests.) Add a job:

```yaml
  mount-e2e:
    runs-on: ubuntu-24.04
    needs: check
    defaults:
      run:
        working-directory: apps/mindmount
    steps:
      - uses: actions/checkout@v6
      - name: Real-mount e2e and benchmark (Docker)
        env:
          MINDMOUNT_SHARE_DIR: /tmp/mindmount-share
        run: docker/mount-e2e/run.sh --bench
```

On a Linux host the share directory can live anywhere under `/` (the root mount is
shared); `/tmp/mindmount-share` avoids needing write access to `/var/lib/docker`.

- [ ] **Step 5: README and commit**

Add a "Mount benchmark" table to the README with the measured numbers (machine, Docker
version, date) next to the spec targets, then:

```bash
chmod +x docker/mount-e2e/run.sh
git add docker/mount-e2e README.md ../../.github/workflows/mindmount.yml
git commit -m "test(mindmount): mount smoothness benchmark and CI e2e job

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

## Spec coverage

| Spec section | Task |
|---|---|
| Architecture (core/adapter/status, CLI, flags, foreground run, SIGTERM flush, stale unmount) | 3, 12 |
| Configuration defaults | 1 (`config.rs`) |
| Metadata (TTLs, READDIRPLUS, negative only after 404, records, re-list) | 3, 4 |
| Content (cache, small files, `keep_cache`, 304, invalidation) | 5 |
| Large files, pinned ranges, read-ahead | 6 |
| Recursive reads | 11 |
| Freshness across mounts | 4, 5, 14 |
| Creating (plain vs exclusive) | 7 |
| Writing (buffers, dirty, commit on flush, inode-owned buffers, orphans) | 7, 9 |
| Request counts table | 7, 8, 9, 14, 15 |
| Base ETag and its scope | 7 |
| Rename | 9 |
| Lost saves (`ESTALE`, log, discard), idempotent retries | 7 (client keys: Plan 4) |
| Folders (local empty folders, rmdir, unlink, `rm -r`) | 9 |
| Links | 3, 4, 12, 14 |
| Permissions, modes, `allow_other`, `--uid/--gid` | 3, 12, 13, 14 |
| Rejected names | 1, 7, 9, 14 |
| Status folder (`errors`, `status`) | 3, 5, 10 |
| Errors and failures (table, timeouts, retries, in-flight limit) | 2, 10, 14 |
| Interrupts | 10 (recorded deviation), 14 |
| Delivery (Dockerfile, compose example, README, Kubernetes, fd passing) | 12, 13 |
| Testing (core, server/client = Plan 4, e2e, benchmark, CI) | 3–11, 14, 15 |
| Open questions (mmap, heuristic, fd passing) | 14, 11, 12 |
| Concurrency model 1–2: per-inode serialization (`InodeLock`) — concurrent opens share one buffer; rename/unlink/folder rename wait for uploads (paused-request tests) | 3 (`locks.rs`), 7 (`concurrent_opens_for_write_share_one_buffer`), 9 (`a_rename_waits_…`, `a_folder_rename_waits_…`, `an_unlink_during_…`), 10 (shutdown) |
| Concurrency model 3: read-your-writes within a mount (new and existing file, separate descriptors) | 7 (`a_reader_sees_a_new_files_content_…`, `a_reader_sees_unsaved_changes_…`) |
| Concurrency model 4: pending-upload key, SHA-256 replay check, follow-up upload; append prefix replay | 7 (`a_lost_save_response_…` ×2), 8 (`a_lost_append_response_…`), 10 (`a_failed_upload_keeps_the_buffer_…`) |
| Concurrency model 5: owned, locked per-mount cache folder; unrelated files survive; two mounts share a parent | 3 (`tests/workdir.rs`, 4 tests) |
| Concurrency model 6: streaming load for partial writes (1 MiB ranges, bounded memory) | 7 (`a_partial_write_to_a_large_file_loads_it_in_one_mib_ranges`, `tests/write_memory.rs`) |
