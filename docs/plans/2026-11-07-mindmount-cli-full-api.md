# CLI: full API coverage and `--json` — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The `mindmount` CLI covers every `/v1` route except `write-batch` and `read-batch`, and every API command can print the server's JSON with a global `--json`.

**Architecture:** `mindmount-client` gains one typed method per missing route. In the CLI, every API command produces a value that is `Serialize` and implements a CLI trait `Text`; one `Printer` (the only reader of `--json`) prints it as JSON or as text. `cat` is the one command that streams bytes in text mode. Commands are split by family into `commands/{files,search,history,admin}.rs`, each a clap `Subcommand` enum flattened into the top-level `Command`.

**Tech Stack:** Rust 2024, clap 4 (derive), reqwest 0.13 (through `mindmount-client`), serde/serde_json, base64 0.22, tokio; tests with `mindmount-testkit` (Postgres and S3 in testcontainers, needs Docker).

**Spec:** `docs/specs/2026-11-06-mindmount-cli-design.md`. Read it before starting a task; this plan argues from it.

## Global Constraints

- Run every command from the repo root. Tests need Docker (testcontainers).
- **Never run two `cargo test` at once.** Wait for a long run with a background run and its completion notice, not `pgrep` loops.
- Every task leaves the workspace green: `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, and the tests the task names. Task 8 runs `cargo test --workspace` and `docker/dev/linux-check.sh`.
- No wire or API behaviour change on the server. Moving `TreeQuery`/`VersionsQuery` into `mindmount-proto` keeps their field names and query-string shape.
- `--json` changes only the printing, never which requests a command sends.
- `--json` output: one compact JSON document per run (`serde_json::to_writer`), then `\n`.
- Exit codes: 0 success; 1 a request or I/O error; 2 a usage error (clap's text, also with `--json`).
- Existing commands keep their current text output (`ls`, `put`, `mv`, `rm`, `grep`, `log`, `glob`, `cat` of one file).
- Integration tests: one `tests/it` binary per crate; add modules there. The CLI crate gets its first one in Task 4.
- Writes are not retried without an idempotency key (`Retry::No`), as the client does today; reads use `Retry::Yes`.
- No calling-platform names in code. No credentials in code or logs.
- Code style: match the surrounding code. Doc comments state the rule and its why; names reveal intent; named constants, early returns.
- Stage files by explicit path, never `git add -A` / `git add .`. Commit messages are `type(scope): what changed` and end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Branch: ask the user before Task 1 which branch to work on (the spec is on the import branch, which has open PR #1).

## File map

| File | Responsibility |
|---|---|
| `crates/mindmount-proto/src/wire.rs` | + `PathQuery`, `TreeQuery`, `VersionsQuery` (query-string shapes shared by server and client) |
| `crates/mindmount-server/src/api/search.rs`, `history.rs` | use the proto query types instead of local copies |
| `crates/mindmount-client/src/endpoints/admin.rs` (new) | ACL, readable ids, anchors, links, tenant settings |
| `crates/mindmount-client/src/endpoints/{files,history,search,tree,batch}.rs` | `read_at`; `versions`, `restore`; `tree`; `delete_folder`, `set_metadata`; `lookup` |
| `crates/mindmount-server/tests/it/client_routes.rs` (new) | client methods against a real server |
| `crates/mindmount-cli/src/output.rs` (new) | `Text`, `Output`, `Printer`, `Done`, `Reported`, error printing |
| `crates/mindmount-cli/src/commands/mod.rs` | `Connection`, `Run`, `Respond`, shared helpers |
| `crates/mindmount-cli/src/commands/files.rs` (new) | `ls stat tree cat put edit mv rm meta lookup` |
| `crates/mindmount-cli/src/commands/cat.rs` (new) | `cat` streaming and its JSON object |
| `crates/mindmount-cli/src/commands/search.rs` (new) | `grep glob` |
| `crates/mindmount-cli/src/commands/history.rs` (new) | `log versions restore` |
| `crates/mindmount-cli/src/commands/admin.rs` (new) | `ln acl anchor settings` |
| `crates/mindmount-cli/src/commands/acl_entry.rs` (new) | `user:bob=rw` parsing |
| `crates/mindmount-cli/src/commands/settings.rs` (new) | `key=value` parsing and merging |
| `crates/mindmount-cli/src/main.rs` | `--json`, dispatch, exit codes |
| `crates/mindmount-cli/tests/it/` (new) | end-to-end: the built binary against a testkit server |
| `README.md` | "CLI" section |

---

### Task 1: Shared query types and the client's read methods

**Files:**
- Modify: `crates/mindmount-proto/src/wire.rs` (after `ChangesQuery`, ~line 69)
- Modify: `crates/mindmount-server/src/api/search.rs:15-21` (delete local `TreeQuery`)
- Modify: `crates/mindmount-server/src/api/history.rs:49-53` (delete local `VersionsQuery`)
- Create: `crates/mindmount-client/src/endpoints/admin.rs`
- Modify: `crates/mindmount-client/src/endpoints/{mod,files,history,search,batch}.rs`
- Create: `crates/mindmount-server/tests/it/client_routes.rs`; Modify: `crates/mindmount-server/tests/it/main.rs` (add `mod client_routes;`)

**Interfaces:**
- Produces (proto `wire`):
  ```rust
  pub struct PathQuery { pub path: String }
  pub struct TreeQuery { pub path: String, pub depth: Option<u32>, pub per_dir: Option<usize>, pub limit: Option<usize> }
  pub struct VersionsQuery { pub path: Option<String>, pub node_id: Option<Uuid> }
  ```
- Produces (`Client`):
  ```rust
  pub async fn tree(&self, query: &TreeQuery) -> Result<TreeResponse>
  pub async fn versions(&self, path: &FsPath) -> Result<VersionsResponse>
  pub async fn lookup(&self, request: &LookupRequest) -> Result<LookupResponse>
  pub async fn read_at(&self, path: &FsPath, change_id: i64) -> Result<Response>
  pub async fn acl(&self, path: &FsPath) -> Result<AclResponse>
  pub async fn readable_ids(&self) -> Result<ReadableIdsResponse>
  pub async fn tenant_settings(&self) -> Result<TenantSettings>
  ```

- [ ] **Step 1: Add the query types to proto with a serialization test**

In `crates/mindmount-proto/src/wire.rs`, add `use uuid::Uuid;` to the imports and, after `ChangesQuery`:

```rust
/// The `?path=` query of the routes that take only a path (`GET /v1/acl`, the `DELETE`s of
/// `/v1/acl`, `/v1/anchors` and `/v1/links`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathQuery {
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeQuery {
    pub path: String,
    pub depth: Option<u32>,
    pub per_dir: Option<usize>,
    pub limit: Option<usize>,
}

/// Exactly one of `path` and `node_id`; a deleted file is reached by its `node_id`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionsQuery {
    pub path: Option<String>,
    pub node_id: Option<Uuid>,
}
```

Add to the `tests` module of `wire.rs`:

```rust
#[test]
fn tree_query_leaves_out_unset_limits() {
    let query = TreeQuery {
        path: "/a".into(),
        depth: Some(2),
        per_dir: None,
        limit: None,
    };
    assert_eq!(serde_urlencoded::to_string(query).unwrap(), "path=%2Fa&depth=2");
}
```

- [ ] **Step 2: Run it**

Run: `cargo test -p mindmount-proto wire::tests`
Expected: PASS (serde_urlencoded skips `None`). If it fails because `None` is written as an empty value, add `#[serde(skip_serializing_if = "Option::is_none")]` to the three `Option` fields of `TreeQuery` and the two of `VersionsQuery`, and re-run.

- [ ] **Step 3: Point the server at the proto types**

In `crates/mindmount-server/src/api/search.rs`, delete the local `TreeQuery` struct (lines 15-21) and add `use mindmount_proto::wire::TreeQuery;`. Remove `use serde::Deserialize;` if nothing else uses it.
In `crates/mindmount-server/src/api/history.rs`, delete the local `VersionsQuery` (lines 49-53, keep nothing of it) and change the import to `use mindmount_proto::wire::{ChangesQuery, VersionsQuery};`. Remove now-unused imports (`serde::Deserialize`, `uuid::Uuid`) only if the compiler reports them unused.

Run: `cargo build -p mindmount-server && cargo test -p mindmount-server --test openapi`
Expected: builds; the OpenAPI test passes unchanged (the `params(...)` attributes, not the structs, describe the query).

- [ ] **Step 4: Write the failing client tests**

Create `crates/mindmount-server/tests/it/client_routes.rs`:

```rust
//! The client's methods for the routes beyond files and search, against a real server.

use crate::common;

use mindmount_client::{Auth, Client};
use mindmount_proto::api::{LookupRequest, PrincipalType};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::types::NodeKind;
use mindmount_proto::wire::TreeQuery;
use common::{TestApp, p};

fn root(app: &TestApp) -> Client {
    Client::new(app.base_url.clone(), Auth::open(app.tenant.clone()))
}

/// A non-admin user: open mode gives a principal `fs:read fs:write` by default.
fn user(app: &TestApp, principal: &str) -> Client {
    Client::new(
        app.base_url.clone(),
        Auth::open(app.tenant.clone()).as_principal(principal),
    )
}

#[tokio::test]
async fn tree_walks_the_folder_breadth_first() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    fs.put(&p("/t/a.md"), "a", None).await.unwrap();
    fs.put(&p("/t/sub/b.md"), "b", None).await.unwrap();
    let query = TreeQuery {
        path: "/t".into(),
        depth: None,
        per_dir: None,
        limit: None,
    };
    let tree = fs.tree(&query).await.unwrap();
    let walked: Vec<(&str, u32)> = tree
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry.depth))
        .collect();
    assert_eq!(walked, [("/t/a.md", 1), ("/t/sub", 1), ("/t/sub/b.md", 2)]);
    assert!(tree.is_complete());
}

#[tokio::test]
async fn versions_names_the_file_even_without_snapshots() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    let written = fs.put(&p("/v.md"), "one", None).await.unwrap();
    let versions = fs.versions(&p("/v.md")).await.unwrap();
    assert_eq!(Some(versions.node_id), written.node_id);
    assert!(versions.versions.is_empty());
}

#[tokio::test]
async fn lookup_finds_a_file_by_node_id() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    let written = fs.put(&p("/l.md"), "x", None).await.unwrap();
    let request = LookupRequest {
        node_ids: Some(vec![written.node_id.unwrap()]),
        external_keys: None,
    };
    let found = fs.lookup(&request).await.unwrap();
    assert_eq!(found.entries.len(), 1);
    assert_eq!(found.entries[0].path, p("/l.md"));
    assert_eq!(found.entries[0].kind, NodeKind::File);
}

#[tokio::test]
async fn read_at_an_unknown_change_is_not_found() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    fs.put(&p("/s.md"), "now", None).await.unwrap();
    let error = fs.read_at(&p("/s.md"), i64::MAX).await.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::NotFound), "{error:?}");
}

#[tokio::test]
async fn acl_shows_the_inherited_root_grant() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    fs.put(&p("/x/a.md"), "x", None).await.unwrap();
    let acl = fs.acl(&p("/x/a.md")).await.unwrap();
    assert_eq!(acl.carrier_path, p("/"));
    assert!(!acl.explicit);
    assert_eq!(acl.entries.len(), 1);
    assert_eq!(acl.entries[0].principal_type, PrincipalType::Tenant);
}

#[tokio::test]
async fn acl_needs_admin() {
    let app = TestApp::spawn().await;
    root(&app).put(&p("/x.md"), "x", None).await.unwrap();
    let error = user(&app, "bob").acl(&p("/x.md")).await.unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Forbidden), "{error:?}");
}

#[tokio::test]
async fn readable_ids_is_everything_for_root() {
    let app = TestApp::spawn().await;
    let ids = root(&app).readable_ids().await.unwrap();
    assert!(ids.all);
}

#[tokio::test]
async fn tenant_settings_start_with_no_overrides() {
    let app = TestApp::spawn().await;
    let settings = root(&app).tenant_settings().await.unwrap();
    assert_eq!(settings, mindmount_proto::api::TenantSettings::default());
}
```

A successful `read_at` needs snapshots, which need `put_anchor` (Task 2); Task 2's restore test covers it.

Add `mod client_routes;` to `crates/mindmount-server/tests/it/main.rs` next to `mod client;`.

- [ ] **Step 5: Run them to see them fail**

Run: `cargo test -p mindmount-server --test it client_routes`
Expected: compile errors: no method `tree`, `versions`, `lookup`, `read_at`, `acl`, `readable_ids`, `tenant_settings` on `Client`.

- [ ] **Step 6: Implement the read methods**

`crates/mindmount-client/src/endpoints/search.rs` — add to the imports `TreeResponse` and `mindmount_proto::wire::TreeQuery`, and to the impl:

```rust
    pub async fn tree(&self, query: &TreeQuery) -> Result<TreeResponse> {
        let builder = self.request(Method::GET, routes::TREE).query(query);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }
```

`crates/mindmount-client/src/endpoints/history.rs` — import `VersionsResponse` and `VersionsQuery`, add:

```rust
    /// The file's snapshots, newest first. Empty when no anchor above it keeps snapshots.
    pub async fn versions(&self, path: &FsPath) -> Result<VersionsResponse> {
        let query = VersionsQuery {
            path: Some(path.as_str().to_owned()),
            node_id: None,
        };
        let builder = self.request(Method::GET, routes::VERSIONS).query(&query);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }
```

`crates/mindmount-client/src/endpoints/batch.rs` — import `LookupRequest, LookupResponse`, add:

```rust
    pub async fn lookup(&self, request: &LookupRequest) -> Result<LookupResponse> {
        let builder = self.request(Method::POST, routes::LOOKUP).json(request);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }
```

`crates/mindmount-client/src/endpoints/files.rs` — replace `read_response` with a shared private helper and add `read_at`:

```rust
    /// The checked response, for streaming a file with `bytes_stream()`. Returns once the
    /// headers arrive; the body stream is the caller's and is not retried.
    pub async fn read_response(&self, path: &FsPath) -> Result<Response> {
        self.stream_from(&file_url(path)).await
    }

    /// The snapshot change `change_id` took of the file now at `path`, as `read_response`.
    pub async fn read_at(&self, path: &FsPath, change_id: i64) -> Result<Response> {
        self.stream_from(&format!("{}?at_change={change_id}", file_url(path)))
            .await
    }

    async fn stream_from(&self, url: &str) -> Result<Response> {
        let builder = self.request(Method::GET, url);
        let response = self
            .attempts(builder, Call::stall(Retry::Yes), |response| async move {
                Ok(response)
            })
            .await?;
        Self::checked(response).await
    }
```

(Keep the body of the old `read_response` exactly as it was inside `stream_from`; only the URL becomes a parameter.)

Create `crates/mindmount-client/src/endpoints/admin.rs`:

```rust
use mindmount_proto::api::{AclResponse, ReadableIdsResponse, TenantSettings};
use mindmount_proto::path::FsPath;
use mindmount_proto::wire::{PathQuery, routes};
use reqwest::Method;

use crate::error::Result;
use crate::transport::{Call, Client, Retry};

fn path_query(path: &FsPath) -> PathQuery {
    PathQuery {
        path: path.as_str().to_owned(),
    }
}

impl Client {
    /// The ACL that governs `path`: its nearest carrier and that carrier's entries.
    pub async fn acl(&self, path: &FsPath) -> Result<AclResponse> {
        let builder = self.request(Method::GET, routes::ACL).query(&path_query(path));
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    pub async fn readable_ids(&self) -> Result<ReadableIdsResponse> {
        let builder = self.request(Method::GET, routes::READABLE_IDS);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    pub async fn tenant_settings(&self) -> Result<TenantSettings> {
        let builder = self.request(Method::GET, routes::TENANT_SETTINGS);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }
}
```

Add `mod admin;` to `crates/mindmount-client/src/endpoints/mod.rs`.

- [ ] **Step 7: Run the tests**

Run: `cargo test -p mindmount-server --test it client_routes`
Expected: all PASS. If `tree_walks_the_folder_breadth_first` disagrees on implicit folder entries, print `tree.entries` and match the server's documented order (breadth-first, name order) rather than changing the server.

- [ ] **Step 8: Lint and commit**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`

```bash
git add crates/mindmount-proto/src/wire.rs crates/mindmount-server/src/api/search.rs \
  crates/mindmount-server/src/api/history.rs crates/mindmount-client/src/endpoints/admin.rs \
  crates/mindmount-client/src/endpoints/mod.rs crates/mindmount-client/src/endpoints/files.rs \
  crates/mindmount-client/src/endpoints/history.rs crates/mindmount-client/src/endpoints/search.rs \
  crates/mindmount-client/src/endpoints/batch.rs crates/mindmount-server/tests/it/client_routes.rs \
  crates/mindmount-server/tests/it/main.rs
git commit -m "feat(client): tree, versions, lookup, read_at, acl, readable ids and settings reads

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 2: The client's write methods

**Files:**
- Modify: `crates/mindmount-client/src/endpoints/admin.rs`, `history.rs`, `tree.rs`
- Test: `crates/mindmount-server/tests/it/client_routes.rs`

**Interfaces:**
- Consumes: Task 1's `PathQuery`, `path_query`, `read_at`, `versions`, `acl`.
- Produces (`Client`):
  ```rust
  pub async fn restore(&self, request: &RestoreRequest) -> Result<EntryMeta>
  pub async fn delete_folder(&self, path: &FsPath) -> Result<DeleteFolderResponse>
  pub async fn set_metadata(&self, request: &SetMetadataRequest) -> Result<EntryMeta>
  pub async fn set_acl(&self, request: &SetAclRequest) -> Result<AclResponse>
  pub async fn clear_acl(&self, path: &FsPath) -> Result<()>
  pub async fn put_anchor(&self, request: &PutAnchorRequest) -> Result<EntryMeta>
  pub async fn delete_anchor(&self, path: &FsPath) -> Result<()>
  pub async fn create_link(&self, request: &CreateLinkRequest) -> Result<EntryMeta>
  pub async fn delete_link(&self, path: &FsPath) -> Result<()>
  pub async fn set_tenant_settings(&self, settings: &TenantSettings) -> Result<TenantSettings>
  ```

- [ ] **Step 1: Write the failing tests**

Append to `crates/mindmount-server/tests/it/client_routes.rs` (extend the imports with `AclEntry, CreateLinkRequest, PutAnchorRequest, RestoreRequest, SetAclRequest, SetMetadataRequest, TenantSettings` and add `use futures::StreamExt;`):

```rust
async fn snapshotted(fs: &Client, folder: &str) {
    fs.put_anchor(&PutAnchorRequest {
        path: p(folder),
        snapshots: Some(true),
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn restore_brings_back_an_old_version_that_read_at_also_serves() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    snapshotted(&fs, "/n").await;
    fs.put(&p("/n/plan.md"), "first", None).await.unwrap();
    fs.put(&p("/n/plan.md"), "second", None).await.unwrap();
    let versions = fs.versions(&p("/n/plan.md")).await.unwrap();
    let oldest = versions.versions.last().unwrap().change_id;

    let mut old = Vec::new();
    let mut stream = fs.read_at(&p("/n/plan.md"), oldest).await.unwrap().bytes_stream();
    while let Some(chunk) = stream.next().await {
        old.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(old, b"first");

    let restored = fs
        .restore(&RestoreRequest {
            change_id: oldest,
            path: None,
            if_version: None,
        })
        .await
        .unwrap();
    assert_eq!(restored.path, p("/n/plan.md"));
    assert_eq!(fs.read(&p("/n/plan.md")).await.unwrap(), "first");
}

#[tokio::test]
async fn delete_folder_counts_the_files() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    fs.put(&p("/d/a.md"), "a", None).await.unwrap();
    fs.put(&p("/d/e/b.md"), "b", None).await.unwrap();
    let deleted = fs.delete_folder(&p("/d")).await.unwrap();
    assert_eq!(deleted.deleted, 2);
    assert!(fs.list_all(&p("/")).await.unwrap().is_empty());
}

#[tokio::test]
async fn set_metadata_shows_in_stat() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    fs.put(&p("/m.md"), "x", None).await.unwrap();
    let request = SetMetadataRequest {
        path: p("/m.md"),
        metadata: serde_json::json!({"owner": "bob"}),
        if_version: None,
    };
    fs.set_metadata(&request).await.unwrap();
    let meta = fs.stat(&p("/m.md")).await.unwrap().metadata.unwrap();
    assert_eq!(meta["owner"], "bob");
}

#[tokio::test]
async fn set_acl_then_clear_acl_returns_to_inheritance() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    fs.put(&p("/s/a.md"), "x", None).await.unwrap();
    let set = fs
        .set_acl(&SetAclRequest {
            path: p("/s"),
            entries: vec![AclEntry {
                principal_type: PrincipalType::User,
                principal_id: "bob".into(),
                can_read: true,
                can_write: false,
            }],
        })
        .await
        .unwrap();
    assert!(set.explicit);
    assert_eq!(set.carrier_path, p("/s"));
    let bob = user(&app, "bob");
    assert_eq!(bob.read(&p("/s/a.md")).await.unwrap(), "x");
    let refused = bob.put(&p("/s/a.md"), "y", None).await.unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::Forbidden), "{refused:?}");

    fs.clear_acl(&p("/s")).await.unwrap();
    assert_eq!(fs.acl(&p("/s/a.md")).await.unwrap().carrier_path, p("/"));
}

#[tokio::test]
async fn anchors_and_links_round_trip() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    fs.put(&p("/target/a.md"), "x", None).await.unwrap();
    let anchor = fs
        .put_anchor(&PutAnchorRequest {
            path: p("/kept"),
            snapshots: None,
        })
        .await
        .unwrap();
    assert!(!anchor.implicit);
    let link = fs
        .create_link(&CreateLinkRequest {
            path: p("/shortcut"),
            target: p("/target"),
            traverse: false,
        })
        .await
        .unwrap();
    assert_eq!(link.link_target, Some(p("/target")));
    assert_eq!(fs.read(&p("/shortcut/a.md")).await.unwrap(), "x");

    fs.delete_link(&p("/shortcut")).await.unwrap();
    fs.delete_anchor(&p("/kept")).await.unwrap();
    let names: Vec<String> = fs
        .list_all(&p("/"))
        .await
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(names, ["target"]);
}

#[tokio::test]
async fn admin_writes_need_admin() {
    let app = TestApp::spawn().await;
    let bob = user(&app, "bob");
    let error = bob
        .put_anchor(&PutAnchorRequest {
            path: p("/a"),
            snapshots: None,
        })
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(ErrorCode::Forbidden), "{error:?}");
}

#[tokio::test]
async fn set_tenant_settings_replaces_and_returns_them() {
    let app = TestApp::spawn().await;
    let fs = root(&app);
    let wanted = TenantSettings {
        snapshot_keep_last: Some(5),
        ..TenantSettings::default()
    };
    assert_eq!(fs.set_tenant_settings(&wanted).await.unwrap(), wanted);
    assert_eq!(fs.tenant_settings().await.unwrap(), wanted);
}
```

`fs.read` returns `Bytes`; comparing with `"first"` works through `PartialEq<str>` on `Bytes`. If it does not compile, compare `&fs.read(..).await.unwrap()[..]` with `b"first"`.

- [ ] **Step 2: Run to see them fail**

Run: `cargo test -p mindmount-server --test it client_routes`
Expected: compile errors for the ten missing methods.

- [ ] **Step 3: Implement**

`crates/mindmount-client/src/endpoints/history.rs` — import `RestoreRequest`, `EntryMeta`; add:

```rust
    /// Writes a snapshot back (`change_id`), to its file's path or `request.path`.
    pub async fn restore(&self, request: &RestoreRequest) -> Result<EntryMeta> {
        let builder = self.request(Method::POST, routes::RESTORE).json(request);
        self.json(builder, Call::metadata(Retry::No)).await
    }
```

`crates/mindmount-client/src/endpoints/tree.rs` — import `DeleteFolderRequest, DeleteFolderResponse, SetMetadataRequest`; add:

```rust
    /// Deletes the folder and everything under it in one request.
    pub async fn delete_folder(&self, path: &FsPath) -> Result<DeleteFolderResponse> {
        let request = DeleteFolderRequest { path: path.clone() };
        let builder = self.request(Method::POST, routes::DELETE_FOLDER).json(&request);
        self.json(builder, Call::metadata(Retry::No)).await
    }

    pub async fn set_metadata(&self, request: &SetMetadataRequest) -> Result<EntryMeta> {
        let builder = self.request(Method::PATCH, routes::METADATA).json(request);
        self.json(builder, Call::metadata(Retry::No)).await
    }
```

`crates/mindmount-client/src/endpoints/admin.rs` — extend imports (`CreateLinkRequest, PutAnchorRequest, SetAclRequest`, `EntryMeta`) and add:

```rust
    /// Replaces the entries of `request.path`, making it a carrier.
    pub async fn set_acl(&self, request: &SetAclRequest) -> Result<AclResponse> {
        let builder = self.request(Method::PUT, routes::ACL).json(request);
        self.json(builder, Call::metadata(Retry::No)).await
    }

    /// Removes the path's own entries: it inherits from its parent again.
    pub async fn clear_acl(&self, path: &FsPath) -> Result<()> {
        self.delete_by_path(routes::ACL, path).await
    }

    pub async fn put_anchor(&self, request: &PutAnchorRequest) -> Result<EntryMeta> {
        let builder = self.request(Method::PUT, routes::ANCHORS).json(request);
        self.json(builder, Call::metadata(Retry::No)).await
    }

    pub async fn delete_anchor(&self, path: &FsPath) -> Result<()> {
        self.delete_by_path(routes::ANCHORS, path).await
    }

    pub async fn create_link(&self, request: &CreateLinkRequest) -> Result<EntryMeta> {
        let builder = self.request(Method::POST, routes::LINKS).json(request);
        self.json(builder, Call::metadata(Retry::No)).await
    }

    pub async fn delete_link(&self, path: &FsPath) -> Result<()> {
        self.delete_by_path(routes::LINKS, path).await
    }

    /// Replaces every setting: a field left `None` reverts to the server default.
    pub async fn set_tenant_settings(&self, settings: &TenantSettings) -> Result<TenantSettings> {
        let builder = self.request(Method::PUT, routes::TENANT_SETTINGS).json(settings);
        self.json(builder, Call::metadata(Retry::No)).await
    }

    async fn delete_by_path(&self, route: &str, path: &FsPath) -> Result<()> {
        let builder = self.request(Method::DELETE, route).query(&path_query(path));
        self.send(builder, Call::metadata(Retry::No)).await?.checked()?;
        Ok(())
    }
```

- [ ] **Step 4: Run the tests**

Run: `cargo test -p mindmount-server --test it client_routes`
Expected: all PASS.

- [ ] **Step 5: Lint and commit**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`

```bash
git add crates/mindmount-client/src/endpoints/admin.rs crates/mindmount-client/src/endpoints/history.rs \
  crates/mindmount-client/src/endpoints/tree.rs crates/mindmount-server/tests/it/client_routes.rs
git commit -m "feat(client): restore, delete-folder, metadata, ACL, anchor, link and settings writes

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 3: The output interface, and the existing commands moved onto it

**Files:**
- Create: `crates/mindmount-cli/src/output.rs`
- Create: `crates/mindmount-cli/src/commands/files.rs`, `search.rs`, `history.rs`
- Modify: `crates/mindmount-cli/src/commands/mod.rs` (keep `Connection`, `Run`, dev constants, `STDIN_MARKER`; move `FileCommand` out), `crates/mindmount-cli/src/main.rs`, `crates/mindmount-cli/Cargo.toml`

**Interfaces:**
- Produces (`output.rs`):
  ```rust
  pub trait Text { fn text(&self, out: &mut dyn Write) -> io::Result<()>; }
  pub trait Output { fn write_json(&self, out: &mut dyn Write) -> io::Result<()>; fn write_text(&self, out: &mut dyn Write) -> io::Result<()>; }
  impl<T: Serialize + Text> Output for T
  pub struct Printer { json: bool }   // Printer::new(json), is_json(), print(&dyn Output) -> anyhow::Result<()>, error(&anyhow::Error)
  pub enum Done { Deleted(FsPath), Unlinked(FsPath), AclCleared(FsPath), AnchorRemoved(FsPath) }
  pub struct Reported;                // error already printed; exit 1 silently
  pub struct Written(pub EntryMeta);  // a write's entry; text "<path> (version N)"
  ```
- Produces (`commands/mod.rs`):
  ```rust
  pub trait Respond { async fn respond(self, client: &Client, printer: &Printer) -> anyhow::Result<()>; }
  ```
- Produces: `FileCommand` (files.rs), `SearchCommand` (search.rs), `HistoryCommand` (history.rs), each `Subcommand + Respond`, flattened into `main.rs`'s `Command`.

Two refinements of the spec's "Code layout", both from Rust constraints. `Serialize` is not object-safe, so the spec's `trait Output: Serialize` becomes two traits: a type implements `Text` and derives/has `Serialize`, and the blanket impl makes it an `Output` that commands pass as `&dyn Output`. And instead of returning a boxed output, a command receives the `Printer` (`Respond::respond`): `cat` must stream in text mode and report per-path errors as it goes, which a returned value cannot do. Commands still never write to stdout themselves, except `cat`'s byte stream.

- [ ] **Step 1: Add dependencies**

In `crates/mindmount-cli/Cargo.toml` `[dependencies]` add:

```toml
base64 = "0.22.1"
serde = { version = "1.0.229", features = ["derive"] }
serde_json = "1.0.154"
```

- [ ] **Step 2: Write `output.rs` with its unit tests first**

Create `crates/mindmount-cli/src/output.rs`:

```rust
//! How API commands print. A command builds a value and hands it to the `Printer`; the
//! printer alone reads `--json`, so a command sends the same requests in both modes.

use std::io::{self, Write};

use mindmount_client::ClientError;
use mindmount_proto::error::ErrorCode;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use serde::Serialize;

/// The human form of a command's result: one record per line, tab-separated fields.
pub trait Text {
    fn text(&self, out: &mut dyn Write) -> io::Result<()>;
}

/// A printable result. Implemented for every `Serialize + Text` type; commands pass
/// `&dyn Output` (`Serialize` itself is not object-safe).
pub trait Output {
    fn write_json(&self, out: &mut dyn Write) -> io::Result<()>;
    fn write_text(&self, out: &mut dyn Write) -> io::Result<()>;
}

impl<T: Serialize + Text> Output for T {
    fn write_json(&self, out: &mut dyn Write) -> io::Result<()> {
        serde_json::to_writer(&mut *out, self)?;
        writeln!(out)
    }

    fn write_text(&self, out: &mut dyn Write) -> io::Result<()> {
        self.text(out)
    }
}

pub struct Printer {
    json: bool,
}

impl Printer {
    pub fn new(json: bool) -> Self {
        Self { json }
    }

    pub fn is_json(&self) -> bool {
        self.json
    }

    pub fn print(&self, output: &dyn Output) -> anyhow::Result<()> {
        let mut out = io::stdout().lock();
        self.render(output, &mut out)?;
        Ok(())
    }

    fn render(&self, output: &dyn Output, out: &mut dyn Write) -> io::Result<()> {
        if self.json {
            output.write_json(out)
        } else {
            output.write_text(out)
        }
    }

    /// Writes `error` to stderr: the server's `code: message`, or its `ApiError` JSON.
    pub fn error(&self, error: &anyhow::Error) {
        let mut err = io::stderr().lock();
        // Nothing useful is left to do if stderr itself fails.
        let _ = self.render_error(error, &mut err);
    }

    fn render_error(&self, error: &anyhow::Error, out: &mut dyn Write) -> io::Result<()> {
        let api_error = match error.downcast_ref::<ClientError>() {
            Some(ClientError::Api {
                error: Some(api), ..
            }) => Some(api),
            _ => None,
        };
        match (self.json, api_error) {
            (true, Some(api)) => {
                serde_json::to_writer(&mut *out, api)?;
                writeln!(out)
            }
            (true, None) => {
                let body = serde_json::json!({
                    "code": CLIENT_ERROR_CODE,
                    "message": format!("{error:#}"),
                });
                serde_json::to_writer(&mut *out, &body)?;
                writeln!(out)
            }
            (false, Some(api)) => writeln!(out, "{}: {}", code_name(api.code), api.message),
            (false, None) => writeln!(out, "error: {error:#}"),
        }
    }
}

/// The `code` of an error that did not come from the server (connection, timeout, I/O).
const CLIENT_ERROR_CODE: &str = "client_error";

/// The wire name of `code` (`not_found`), as the server's JSON spells it.
fn code_name(code: ErrorCode) -> String {
    serde_json::to_value(code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{code:?}"))
}

/// The error of a command that already printed its errors (`cat` with a failing path):
/// exit 1 without printing again.
#[derive(Debug)]
pub struct Reported;

impl std::fmt::Display for Reported {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("errors were reported above")
    }
}

impl std::error::Error for Reported {}

/// The result of a route that answers with no body, so `--json` still prints a document:
/// `{"deleted": "/a.txt"}`. The text form is empty, as Unix `rm` prints nothing.
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Done {
    Deleted(FsPath),
    Unlinked(FsPath),
    AclCleared(FsPath),
    AnchorRemoved(FsPath),
}

impl Text for Done {
    fn text(&self, _out: &mut dyn Write) -> io::Result<()> {
        Ok(())
    }
}

/// A write's resulting entry (`put`, `edit`, `meta set`, `restore`): the full entry in
/// JSON, `<path> (version N)` in text.
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub struct Written(pub EntryMeta);

impl Text for Written {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        match self.0.version {
            Some(version) => writeln!(out, "{} (version {version})", self.0.path),
            None => writeln!(out, "{} (version unknown)", self.0.path),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// What `printer` prints for `output`.
    pub(crate) fn printed(json: bool, output: &dyn Output) -> String {
        let mut out = Vec::new();
        Printer::new(json).render(output, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn api_error(code: ErrorCode, message: &str) -> anyhow::Error {
        let body = serde_json::json!({
            "code": code, "message": message, "request_id": "r1"
        });
        anyhow::Error::new(ClientError::Api {
            status: 404,
            error: Some(serde_json::from_value(body).unwrap()),
        })
    }

    fn rendered_error(json: bool, error: &anyhow::Error) -> String {
        let mut out = Vec::new();
        Printer::new(json).render_error(error, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn done_is_a_json_object_and_prints_nothing_as_text() {
        let done = Done::Deleted(FsPath::parse("/a.txt").unwrap());
        assert_eq!(printed(true, &done), "{\"deleted\":\"/a.txt\"}\n");
        assert_eq!(printed(false, &done), "");
    }

    #[test]
    fn a_server_error_prints_its_code_and_message() {
        let error = api_error(ErrorCode::NotFound, "no such file: /a");
        assert_eq!(rendered_error(false, &error), "not_found: no such file: /a\n");
        let json: serde_json::Value =
            serde_json::from_str(&rendered_error(true, &error)).unwrap();
        assert_eq!(json["code"], "not_found");
        assert_eq!(json["request_id"], "r1");
    }

    #[test]
    fn a_client_error_is_json_with_the_client_error_code() {
        let error = anyhow::Error::new(ClientError::Timeout);
        let json: serde_json::Value =
            serde_json::from_str(&rendered_error(true, &error)).unwrap();
        assert_eq!(json["code"], CLIENT_ERROR_CODE);
        assert_eq!(json["message"], "request timed out");
        assert_eq!(rendered_error(false, &error), "error: request timed out\n");
    }
}
```

If `ApiError` has fields beyond `code`, `message`, `path`, `request_id` without serde defaults, add them to the JSON body in `api_error`.

- [ ] **Step 3: Run the output tests**

Add `mod output;` to `main.rs` (next to `mod commands;`).
Run: `cargo test -p mindmount-cli output::tests`
Expected: PASS (the module compiles on its own; nothing uses it yet, so `#[allow(dead_code)]` is not needed in a test build, but `clippy` may warn: Step 7 wires it in).

- [ ] **Step 4: Add `Respond` and split the existing commands**

In `crates/mindmount-cli/src/commands/mod.rs`: keep `Connection`, `Run`, `STDIN_MARKER`, the `DEV_*` constants, `mod keys; mod migrate; mod token;` and their `pub use`. Delete `FileCommand`, `grep_output`, `put_summary`, their `impl Run`, and the tests that test them (they move below). Add:

```rust
mod files;
mod history;
mod search;

pub use files::FileCommand;
pub use history::HistoryCommand;
pub use search::SearchCommand;

use mindmount_client::Client;

use crate::output::Printer;

/// An API command: sends its requests with `client` and hands its result to `printer`.
pub trait Respond {
    async fn respond(self, client: &Client, printer: &Printer) -> anyhow::Result<()>;
}
```

Create `crates/mindmount-cli/src/commands/files.rs` with `ls`, `cat` (single path, unchanged for now: Task 5 rewrites it), `put`, `mv`, `rm` moved from the old enum:

```rust
use std::io::{self, Write};

use mindmount_client::Client;
use mindmount_client::reqwest::Body;
use mindmount_proto::api::MoveResponse;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::ListResponse;
use clap::Subcommand;
use futures::StreamExt;
use tokio_util::io::ReaderStream;

use super::{Respond, STDIN_MARKER};
use crate::output::{Done, Printer, Text, Written};

#[derive(Subcommand)]
pub enum FileCommand {
    /// List a folder.
    Ls { path: FsPath },
    /// Print a file to stdout.
    Cat { path: FsPath },
    /// Upload a local file ("-" for stdin).
    Put { local: String, remote: FsPath },
    /// Move or rename.
    Mv {
        from: FsPath,
        to: FsPath,
        #[arg(long)]
        overwrite: bool,
    },
    /// Delete a file.
    Rm { path: FsPath },
}

impl Respond for FileCommand {
    async fn respond(self, client: &Client, printer: &Printer) -> anyhow::Result<()> {
        match self {
            Self::Ls { path } => {
                let entries = client.list_all(&path).await?;
                printer.print(&ListResponse {
                    entries,
                    next_cursor: None,
                })
            }
            Self::Cat { path } => {
                let mut stream = client.read_response(&path).await?.bytes_stream();
                let mut out = io::stdout().lock();
                while let Some(chunk) = stream.next().await {
                    out.write_all(&chunk?)?;
                }
                Ok(())
            }
            Self::Put { local, remote } => {
                let body = if local == STDIN_MARKER {
                    Body::wrap_stream(ReaderStream::new(tokio::io::stdin()))
                } else {
                    Body::wrap_stream(ReaderStream::new(tokio::fs::File::open(&local).await?))
                };
                printer.print(&Written(client.put(&remote, body, None).await?))
            }
            Self::Mv {
                from,
                to,
                overwrite,
            } => printer.print(&client.move_path(&from, &to, overwrite).await?),
            Self::Rm { path } => {
                client.delete(&path).await?;
                printer.print(&Done::Deleted(path))
            }
        }
    }
}

impl Text for ListResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for entry in &self.entries {
            let size = entry.size_bytes.map_or("-".into(), |s| s.to_string());
            writeln!(out, "{}\t{size}\t{}", entry.kind.as_str(), entry.name)?;
        }
        Ok(())
    }
}

impl Text for MoveResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        writeln!(out, "moved {} node(s)", self.moved)
    }
}
```

Copy the `Mv` field attributes exactly as they are in the old enum (check whether `overwrite` is `#[arg(long)]` there; keep it identical). Copy the old `Cat`, `Put`, `Mv`, `Rm` doc comments verbatim.

Create `crates/mindmount-cli/src/commands/search.rs` with `grep` and `glob` moved from the old enum: copy the old `Grep { .. }` variant (all its fields and `#[arg]` attributes) and `Glob` variant verbatim, and `grep_output` verbatim. Then:

```rust
use std::io::{self, Write};

use mindmount_client::Client;
use mindmount_proto::api::{GlobRequest, GlobResponse, GrepLine, GrepOutput, GrepRequest};
use mindmount_proto::path::FsPath;
use clap::Subcommand;
use serde::Serialize;

use super::Respond;
use crate::output::{Printer, Text};

#[derive(Subcommand)]
pub enum SearchCommand {
    // Grep { ... } and Glob { ... } copied verbatim from the old FileCommand.
}

/// `grep`'s lines, collected: the server's NDJSON lines in order, summary last.
#[derive(Serialize)]
#[serde(transparent)]
pub struct GrepResults(pub Vec<GrepLine>);

impl Respond for SearchCommand {
    async fn respond(self, client: &Client, printer: &Printer) -> anyhow::Result<()> {
        match self {
            Self::Grep {
                pattern,
                path,
                ignore_case,
                fixed,
                files_only,
                count,
                include,
            } => {
                let request = GrepRequest {
                    path,
                    pattern,
                    fixed,
                    case_insensitive: ignore_case,
                    include_glob: include,
                    output: grep_output(files_only, count),
                    context_lines: 0,
                    limit: None,
                };
                printer.print(&GrepResults(client.grep(&request).await?))
            }
            Self::Glob { pattern, path } => {
                let request = GlobRequest {
                    path,
                    pattern,
                    limit: None,
                };
                printer.print(&client.glob(&request).await?)
            }
        }
    }
}

impl Text for GrepResults {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for line in &self.0 {
            match line {
                GrepLine::Match {
                    path,
                    line_number,
                    line,
                    ..
                } => writeln!(out, "{path}:{line_number}:{line}")?,
                GrepLine::File {
                    path,
                    count: Some(n),
                } => writeln!(out, "{path}:{n}")?,
                GrepLine::File { path, count: None } => writeln!(out, "{path}")?,
                GrepLine::Summary {
                    truncated_reason: Some(reason),
                    ..
                } => eprintln!("results truncated: {reason:?}"),
                GrepLine::Summary { .. } => {}
            }
        }
        Ok(())
    }
}

impl Text for GlobResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for path in &self.paths {
            writeln!(out, "{path}")?;
        }
        if let Some(reason) = self.truncated_reason {
            eprintln!("results truncated: {reason:?}");
        }
        Ok(())
    }
}
```

(`GrepLine` derives `Serialize`; its `#[serde(from = ...)]` affects only deserializing.)

Create `crates/mindmount-cli/src/commands/history.rs` with `log` moved verbatim (variant and attributes) and:

```rust
use std::io::{self, Write};

use mindmount_client::Client;
use mindmount_proto::api::ChangesResponse;
use mindmount_proto::path::FsPath;
use clap::Subcommand;

use super::Respond;
use crate::output::{Printer, Text};

#[derive(Subcommand)]
pub enum HistoryCommand {
    /// Show the change log.
    Log {
        path: FsPath,
        #[arg(short = 'r')]
        recursive: bool,
        #[arg(short = 'n', default_value_t = 50)]
        limit: usize,
    },
}

impl Respond for HistoryCommand {
    async fn respond(self, client: &Client, printer: &Printer) -> anyhow::Result<()> {
        match self {
            Self::Log {
                path,
                recursive,
                limit,
            } => printer.print(&client.changes(&path, recursive, Some(limit)).await?),
        }
    }
}

impl Text for ChangesResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for change in &self.changes {
            let shown = change
                .path
                .as_ref()
                .map_or("<redacted>".into(), |path| path.to_string());
            writeln!(
                out,
                "{}\t{}\t{}\t{shown}",
                change.created_at.to_rfc3339(),
                change.actor,
                change.op.as_str()
            )?;
        }
        if self.next_cursor.is_some() {
            eprintln!("more changes exist; raise -n or narrow the query");
        }
        Ok(())
    }
}
```

- [ ] **Step 5: Move the old command tests and add text-form tests**

Move `grep_files_only_conflicts_with_count` and `a_path_argument_must_be_a_valid_fs_path` into a `#[cfg(test)] mod tests` in `search.rs` and `files.rs` respectively (they use `crate::Cli`; keep their bodies). Replace `put_shows_the_version_or_says_it_is_unknown` with a test in `output.rs`'s tests:

```rust
    #[test]
    fn a_write_shows_its_version_or_says_it_is_unknown() {
        let mut entry = mindmount_proto::types::EntryMeta::implicit_dir(
            FsPath::parse("/a.md").unwrap(),
            true,
        );
        entry.version = Some(3);
        assert_eq!(printed(false, &Written(entry.clone())), "/a.md (version 3)\n");
        entry.version = None;
        assert_eq!(printed(false, &Written(entry)), "/a.md (version unknown)\n");
    }
```

Add to `files.rs` tests:

```rust
    #[test]
    fn ls_prints_kind_size_and_name() {
        let mut file = EntryMeta::implicit_dir(FsPath::parse("/d/a.md").unwrap(), true);
        file.kind = mindmount_proto::types::NodeKind::File;
        file.size_bytes = Some(3);
        let dir = EntryMeta::implicit_dir(FsPath::parse("/d/sub").unwrap(), true);
        let listing = ListResponse {
            entries: vec![file, dir],
            next_cursor: None,
        };
        assert_eq!(
            crate::output::tests::printed(false, &listing),
            "file\t3\ta.md\ndir\t-\tsub\n"
        );
    }
```

(Import `mindmount_proto::types::EntryMeta` in the test module. If `NodeKind::Dir.as_str()` is not `"dir"`, use what `as_str` returns in the expected string.)

- [ ] **Step 6: Wire `--json`, dispatch and exit codes in `main.rs`**

In `crates/mindmount-cli/src/main.rs`:

```rust
use std::process::ExitCode;

use output::{Printer, Reported};
use commands::{Respond, Run};

#[derive(Parser)]
#[command(name = "mindmount", about = "Multi-tenant file service for agents")]
struct Cli {
    #[command(flatten)]
    connection: commands::Connection,
    /// Print API results as JSON (the server's response shape) instead of text.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}
```

In `enum Command`, replace `#[command(flatten)] File(commands::FileCommand),` with:

```rust
    #[command(flatten)]
    File(commands::FileCommand),
    #[command(flatten)]
    Search(commands::SearchCommand),
    #[command(flatten)]
    History(commands::HistoryCommand),
```

Replace `main` and `run`:

```rust
#[tokio::main]
async fn main() -> ExitCode {
    let tracer_provider = match mindmount_server::telemetry::init_tracing() {
        Ok(provider) => provider,
        Err(error) => {
            eprintln!("Error: {error:?}");
            return ExitCode::FAILURE;
        }
    };
    let cli = Cli::parse();
    let code = run(cli).await;
    if let Some(provider) = tracer_provider
        && let Err(error) = provider.shutdown()
    {
        tracing::warn!(%error, "could not flush traces on exit");
    }
    code
}

async fn run(cli: Cli) -> ExitCode {
    let connection = &cli.connection;
    let printer = Printer::new(cli.json);
    let client = connection.client();
    let result = match cli.command {
        Command::File(command) => command.respond(&client, &printer).await,
        Command::Search(command) => command.respond(&client, &printer).await,
        Command::History(command) => command.respond(&client, &printer).await,
        other => return run_local(other, connection).await,
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            if !error.is::<Reported>() {
                printer.error(&error);
            }
            ExitCode::FAILURE
        }
    }
}

/// The commands that do not talk to the file API: errors print as before (`Error: ...`).
async fn run_local(command: Command, connection: &commands::Connection) -> ExitCode {
    let result = match command {
        Command::Serve { config } => async {
            mindmount_server::app::serve(Config::load(config.as_deref())?).await
        }
        .await,
        Command::Migrate(args) => args.run(connection).await,
        Command::Keys { command } => command.run(connection).await,
        Command::Token { command } => command.run(connection).await,
        #[cfg(all(feature = "mount", target_os = "linux"))]
        Command::Mount(args) => args.run(connection).await,
        Command::File(_) | Command::Search(_) | Command::History(_) => {
            unreachable!("API commands are dispatched by `run`")
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error:?}");
            ExitCode::FAILURE
        }
    }
}
```

The `Serve` arm is an `async` block so `?` works inside a function that returns `ExitCode`.

`Connection::client()` is cheap (it builds a reqwest client): creating it for local commands is unused but harmless; if clippy or a reviewer objects, create it inside the API arms only.

- [ ] **Step 7: Build, run the unit tests, lint**

Run: `cargo test -p mindmount-cli`
Expected: PASS (unit tests only; this crate has no integration tests yet).
Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`
Expected: clean.

Manual smoke test is Task 4's job (it adds the end-to-end harness).

- [ ] **Step 8: Commit**

```bash
git add crates/mindmount-cli/Cargo.toml Cargo.lock crates/mindmount-cli/src/output.rs \
  crates/mindmount-cli/src/main.rs crates/mindmount-cli/src/commands/mod.rs \
  crates/mindmount-cli/src/commands/files.rs crates/mindmount-cli/src/commands/search.rs \
  crates/mindmount-cli/src/commands/history.rs
git commit -m "feat(cli): one printer with a global --json, existing commands moved onto it

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 4: End-to-end harness, and the existing commands under it

**Files:**
- Modify: `crates/mindmount-cli/Cargo.toml` (`[dev-dependencies]`)
- Create: `crates/mindmount-cli/tests/it/main.rs`, `crates/mindmount-cli/tests/it/harness.rs`, `crates/mindmount-cli/tests/it/basics.rs`

**Interfaces:**
- Consumes: the `mindmount` binary (`env!("CARGO_BIN_EXE_mindmount")`), `mindmount_testkit::TestServer`.
- Produces (`harness.rs`, used by Tasks 5–7):
  ```rust
  pub struct Fs { pub server: TestServer, token: Option<String> }
  impl Fs {
      pub async fn open() -> Self;                        // open mode, root of a fresh tenant
      pub async fn jwt() -> (Self, Issuer);               // JWT mode; `as_user` picks the caller
      pub fn as_token(&self, token: String) -> Self;      // same server, another caller
      pub async fn run(&self, args: &[&str]) -> Ran;
      pub async fn run_stdin(&self, args: &[&str], stdin: &[u8]) -> Ran;
  }
  pub struct Issuer;  // Issuer::token(&self, tenant, subject, scope) -> String
  pub struct Ran { pub code: i32, pub stdout: String, pub stdout_bytes: Vec<u8>, pub stderr: String }
  impl Ran { pub fn ok(self) -> Self; pub fn json(&self) -> serde_json::Value; }
  ```

- [ ] **Step 1: Add dev-dependencies**

```toml
[dev-dependencies]
mindmount-testkit = { path = "../mindmount-testkit" }
chrono = "0.4.45"
serde_json = "1.0.154"
tempfile = "3.27.0"
uuid = { version = "1.29.0", features = ["v4"] }
```

(`tempfile` is already there; keep one line.)

- [ ] **Step 2: Write the harness**

`crates/mindmount-cli/tests/it/main.rs`:

```rust
//! The `mindmount` binary against an in-process server (`mindmount-testkit`).

mod basics;
mod harness;
```

`crates/mindmount-cli/tests/it/harness.rs`:

```rust
#![allow(dead_code)]

use std::process::Stdio;

use mindmount_server::auth::dev::{TokenRequest, generate_keypair, mint_token};
use mindmount_server::config::{AuthConfig, AuthMode, IssuerConfig};
use mindmount_testkit::TestServer;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const ISSUER: &str = "mindmount-cli-test";
const AUDIENCE: &str = "mindmount-cli-test";
const TOKEN_TTL_SECS: i64 = 3600;
pub const ADMIN_SCOPE: &str = "fs:read fs:write fs:admin";
pub const USER_SCOPE: &str = "fs:read fs:write";

/// The CLI pointed at one test server, as one caller.
pub struct Fs {
    pub server: TestServer,
    token: Option<String>,
}

/// Signs tokens the server of `Fs::jwt` trusts.
pub struct Issuer {
    private_pem: String,
}

impl Issuer {
    pub fn token(&self, tenant: &str, subject: &str, scope: &str) -> String {
        let request = TokenRequest {
            issuer: ISSUER.to_owned(),
            audience: AUDIENCE.to_owned(),
            tenant: tenant.to_owned(),
            subject: subject.to_owned(),
            groups: Vec::new(),
            scope: scope.to_owned(),
            paths: None,
            expires_at: chrono::Utc::now().timestamp() + TOKEN_TTL_SECS,
        };
        mint_token(&self.private_pem, &request).expect("mint token")
    }
}

/// One finished run of the binary.
pub struct Ran {
    pub code: i32,
    pub stdout: String,
    pub stdout_bytes: Vec<u8>,
    pub stderr: String,
}

impl Ran {
    /// Asserts exit status 0.
    pub fn ok(self) -> Self {
        assert_eq!(self.code, 0, "stderr: {}\nstdout: {}", self.stderr, self.stdout);
        self
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|error| panic!("stdout is not JSON ({error}): {}", self.stdout))
    }
}

impl Fs {
    pub async fn open() -> Self {
        Self {
            server: TestServer::spawn().await,
            token: None,
        }
    }

    pub async fn jwt() -> (Self, Issuer) {
        let keys = generate_keypair();
        let public_key_file =
            std::env::temp_dir().join(format!("mindmount-cli-test-{}.pem", uuid::Uuid::new_v4()));
        std::fs::write(&public_key_file, &keys.public_pem).expect("write public key");
        let server = TestServer::spawn_with(|config| {
            config.auth = AuthConfig {
                mode: AuthMode::Jwt,
                issuers: vec![IssuerConfig {
                    issuer: ISSUER.to_owned(),
                    audience: AUDIENCE.to_owned(),
                    jwks_url: None,
                    public_key_file: Some(public_key_file.clone()),
                    hs256_secret_env: None,
                }],
                allow_hs256: false,
            };
        })
        .await;
        let _ = std::fs::remove_file(&public_key_file);
        let fs = Self {
            server,
            token: None,
        };
        (
            fs,
            Issuer {
                private_pem: keys.private_pem,
            },
        )
    }

    pub fn as_token(&self, token: String) -> Self {
        Self {
            server: self.server.clone(),
            token: Some(token),
        }
    }

    pub async fn run(&self, args: &[&str]) -> Ran {
        self.run_stdin(args, &[]).await
    }

    pub async fn run_stdin(&self, args: &[&str], stdin: &[u8]) -> Ran {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mindmount"));
        command
            .env_remove("MINDMOUNT_TOKEN")
            .env_remove("MINDMOUNT_SERVER")
            .env_remove("MINDMOUNT_TENANT")
            .args(["--server", &self.server.base_url, "--tenant", &self.server.tenant])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(token) = &self.token {
            command.args(["--token", token]);
        }
        let mut child = command.args(args).spawn().expect("spawn mindmount");
        let mut input = child.stdin.take().unwrap();
        input.write_all(stdin).await.unwrap();
        drop(input);
        let output = child.wait_with_output().await.unwrap();
        Ran {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stdout_bytes: output.stdout,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }
}
```

If `TestServer` does not derive `Clone`, it does (`#[derive(Clone)]` in testkit). If the `config.auth` field names differ, copy them from `crates/mindmount-server/tests/common/mod.rs` `spawn_jwt`.

- [ ] **Step 3: Write the basics tests**

`crates/mindmount-cli/tests/it/basics.rs`:

```rust
//! The commands that existed before `--json`, and the exit codes.

use crate::harness::Fs;

#[tokio::test]
async fn put_ls_cat_mv_rm_keep_their_text_output() {
    let fs = Fs::open().await;
    let put = fs.run_stdin(&["put", "-", "/d/a.md"], b"hello").await.ok();
    assert_eq!(put.stdout, "/d/a.md (version 1)\n");
    let ls = fs.run(&["ls", "/d"]).await.ok();
    assert_eq!(ls.stdout, "file\t5\ta.md\n");
    assert_eq!(fs.run(&["cat", "/d/a.md"]).await.ok().stdout, "hello");
    let moved = fs.run(&["mv", "/d/a.md", "/d/b.md"]).await.ok();
    assert_eq!(moved.stdout, "moved 1 node(s)\n");
    let removed = fs.run(&["rm", "/d/b.md"]).await.ok();
    assert_eq!(removed.stdout, "");
}

#[tokio::test]
async fn every_existing_command_prints_json_with_the_flag() {
    let fs = Fs::open().await;
    let put = fs.run_stdin(&["--json", "put", "-", "/j/a.md"], b"needle").await.ok();
    assert_eq!(put.json()["path"], "/j/a.md");
    assert_eq!(fs.run(&["--json", "ls", "/j"]).await.ok().json()["entries"][0]["name"], "a.md");
    let grep = fs.run(&["--json", "grep", "needle", "/j"]).await.ok().json();
    assert!(grep.as_array().unwrap().iter().any(|line| line["type"] == "match"));
    let glob = fs.run(&["--json", "glob", "*.md", "/j"]).await.ok().json();
    assert_eq!(glob["paths"][0], "/j/a.md");
    let log = fs.run(&["--json", "log", "/j/a.md"]).await.ok().json();
    assert_eq!(log["changes"][0]["op"], "create");
    let moved = fs.run(&["--json", "mv", "/j/a.md", "/j/b.md"]).await.ok().json();
    assert_eq!(moved["moved"], 1);
    let removed = fs.run(&["--json", "rm", "/j/b.md"]).await.ok().json();
    assert_eq!(removed, serde_json::json!({"deleted": "/j/b.md"}));
}

#[tokio::test]
async fn a_request_error_exits_1_with_the_server_code() {
    let fs = Fs::open().await;
    let text = fs.run(&["rm", "/missing.md"]).await;
    assert_eq!(text.code, 1);
    assert!(text.stderr.starts_with("not_found: "), "{}", text.stderr);
    let json = fs.run(&["--json", "rm", "/missing.md"]).await;
    assert_eq!(json.code, 1);
    let error: serde_json::Value = serde_json::from_str(json.stderr.trim()).unwrap();
    assert_eq!(error["code"], "not_found");
}

#[tokio::test]
async fn a_usage_error_exits_2_with_clap_text_even_with_json() {
    let fs = Fs::open().await;
    let ran = fs.run(&["--json", "ls", "relative"]).await;
    assert_eq!(ran.code, 2);
    assert!(serde_json::from_str::<serde_json::Value>(&ran.stderr).is_err());
}
```

The `log` op name for a first write: check `ChangeOp::as_str()` (likely `"create"`); use the serde name the JSON shows.

- [ ] **Step 4: Run them**

Run: `cargo test -p mindmount-cli --test it`
Expected: all PASS. A failure here means Task 3 changed an existing text output or the JSON wiring: fix Task 3's code, not the expectation (the expectations are the current outputs).

- [ ] **Step 5: Lint and commit**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`

```bash
git add crates/mindmount-cli/Cargo.toml Cargo.lock crates/mindmount-cli/tests/it/main.rs \
  crates/mindmount-cli/tests/it/harness.rs crates/mindmount-cli/tests/it/basics.rs
git commit -m "test(cli): end-to-end harness running the binary against a test server

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 5: `cat` with several paths, `--at`, and its JSON object

**Files:**
- Create: `crates/mindmount-cli/src/commands/cat.rs`
- Modify: `crates/mindmount-cli/src/commands/files.rs` (the `Cat` variant), `crates/mindmount-cli/src/commands/mod.rs` (`mod cat;`), `crates/mindmount-cli/src/main.rs` (usage check)
- Create: `crates/mindmount-cli/tests/it/cat.rs`; Modify: `tests/it/main.rs`

**Interfaces:**
- Consumes: `Client::read_response`, `Client::read_at` (Task 1), `Printer`, `Reported`, `Text` (Task 3).
- Produces:
  ```rust
  pub struct CatFile { pub path: FsPath, pub etag: Option<String>, pub media_type: Option<String>, pub size_bytes: u64, #[serde(flatten)] pub content: Content }
  pub enum Content { Content(String), ContentBase64(String) }
  impl CatFile { pub fn new(path: FsPath, etag: Option<String>, media_type: Option<String>, bytes: &[u8]) -> Self }
  pub async fn cat(client: &Client, printer: &Printer, paths: Vec<FsPath>, at: Option<i64>) -> anyhow::Result<()>
  impl FileCommand { pub fn check_usage(&self) -> Result<(), String> }
  ```

- [ ] **Step 1: Write the unit tests for the JSON object**

Create `crates/mindmount-cli/src/commands/cat.rs` with the tests first (the module body follows in Step 3):

```rust
#[cfg(test)]
mod tests {
    use super::*;

    fn path() -> FsPath {
        FsPath::parse("/a.txt").unwrap()
    }

    #[test]
    fn text_content_is_a_string() {
        let file = CatFile::new(path(), Some("\"e1\"".into()), Some("text/plain".into()), b"hi\n");
        let json = serde_json::to_value(&file).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "path": "/a.txt", "etag": "\"e1\"", "media_type": "text/plain",
                "size_bytes": 3, "content": "hi\n"
            })
        );
    }

    #[test]
    fn non_utf8_content_is_base64() {
        let file = CatFile::new(path(), None, None, &[0xff, 0x00]);
        let json = serde_json::to_value(&file).unwrap();
        assert_eq!(json["content_base64"], "/wA=");
        assert!(json.get("content").is_none());
    }
}
```

- [ ] **Step 2: Run to see it fail**

Add `mod cat;` to `commands/mod.rs`.
Run: `cargo test -p mindmount-cli cat::tests`
Expected: FAIL to compile (`CatFile` undefined).

- [ ] **Step 3: Implement `cat.rs`**

Put above the tests:

```rust
//! `cat`: one `GET` per path. Text mode streams the bytes, as Unix `cat`; `--json` prints
//! what each `GET` returned. A failing path is reported and the others are still printed.

use std::io::{self, Write};

use mindmount_client::Client;
use mindmount_client::reqwest::Response;
use mindmount_client::reqwest::header::{CONTENT_TYPE, ETAG};
use mindmount_proto::path::FsPath;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures::StreamExt;
use serde::Serialize;

use crate::output::{Printer, Reported, Text};

/// One file as `cat --json` prints it: only what the `GET` itself returned, so every field
/// describes exactly the bytes read. The full entry is `stat`'s job.
#[derive(Debug, Serialize)]
pub struct CatFile {
    pub path: FsPath,
    pub etag: Option<String>,
    pub media_type: Option<String>,
    pub size_bytes: u64,
    #[serde(flatten)]
    pub content: Content,
}

/// UTF-8 text as a JSON string; anything else as base64, since JSON cannot hold raw bytes.
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Content {
    Content(String),
    ContentBase64(String),
}

impl CatFile {
    pub fn new(
        path: FsPath,
        etag: Option<String>,
        media_type: Option<String>,
        bytes: &[u8],
    ) -> Self {
        let content = match std::str::from_utf8(bytes) {
            Ok(text) => Content::Content(text.to_owned()),
            Err(_) => Content::ContentBase64(BASE64.encode(bytes)),
        };
        Self {
            path,
            etag,
            media_type,
            size_bytes: bytes.len() as u64,
            content,
        }
    }

    async fn read(path: FsPath, response: Response) -> anyhow::Result<Self> {
        let header = |name| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        let etag = header(ETAG);
        let media_type = header(CONTENT_TYPE);
        let bytes = response.bytes().await?;
        Ok(Self::new(path, etag, media_type, &bytes))
    }
}

impl Text for CatFile {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        match &self.content {
            Content::Content(text) => out.write_all(text.as_bytes()),
            Content::ContentBase64(encoded) => writeln!(out, "{encoded}"),
        }
    }
}

impl Text for Vec<CatFile> {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        self.iter().try_for_each(|file| file.text(out))
    }
}

pub async fn cat(
    client: &Client,
    printer: &Printer,
    paths: Vec<FsPath>,
    at: Option<i64>,
) -> anyhow::Result<()> {
    let requested = paths.len();
    let mut read = Vec::new();
    let mut failed = false;
    for path in paths {
        let response = match at {
            Some(change_id) => client.read_at(&path, change_id).await,
            None => client.read_response(&path).await,
        };
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                printer.error(&error.into());
                failed = true;
                continue;
            }
        };
        if printer.is_json() {
            read.push(CatFile::read(path, response).await?);
        } else {
            stream_to_stdout(response).await?;
        }
    }
    if printer.is_json() {
        match (requested, read.pop()) {
            (1, Some(only)) => printer.print(&only)?,
            (1, None) => {}
            (_, last) => {
                read.extend(last);
                printer.print(&read)?;
            }
        }
    }
    if failed {
        return Err(Reported.into());
    }
    Ok(())
}

async fn stream_to_stdout(response: Response) -> anyhow::Result<()> {
    let mut stream = response.bytes_stream();
    let mut out = io::stdout().lock();
    while let Some(chunk) = stream.next().await {
        out.write_all(&chunk?)?;
    }
    out.flush()?;
    Ok(())
}
```

`mindmount_client` re-exports `reqwest`, so `mindmount_client::reqwest::header::{CONTENT_TYPE, ETAG}` resolves. Holding the stdout lock across `.await` is fine here (single-threaded use, no other writer); if clippy flags `await_holding_lock`, take the lock per chunk instead.

- [ ] **Step 4: Run the unit tests**

Run: `cargo test -p mindmount-cli cat::tests`
Expected: PASS.

- [ ] **Step 5: Switch the `Cat` command over and add the usage check**

In `files.rs`, replace the `Cat` variant and its arm:

```rust
    /// Print files to stdout, one after the other ("--at" reads a snapshot of one file).
    Cat {
        #[arg(required = true)]
        paths: Vec<FsPath>,
        /// A change id from `versions`: print the snapshot that change took.
        #[arg(long)]
        at: Option<i64>,
    },
```

```rust
            Self::Cat { paths, at } => super::cat::cat(client, printer, paths, at).await,
```

Add the usage check to `files.rs`:

```rust
impl FileCommand {
    /// Rules clap cannot express. A violation is a usage error (exit 2).
    pub fn check_usage(&self) -> Result<(), String> {
        match self {
            Self::Cat {
                paths,
                at: Some(_),
            } if paths.len() > 1 => {
                Err("--at takes one path: a change id names a version of one file".into())
            }
            _ => Ok(()),
        }
    }
}
```

In `main.rs`, right after `let cli = Cli::parse();`:

```rust
    if let Err(message) = cli.command.check_usage() {
        Cli::command()
            .error(clap::error::ErrorKind::ArgumentConflict, message)
            .exit();
    }
```

and add to `impl Command` (create it if missing):

```rust
impl Command {
    fn check_usage(&self) -> Result<(), String> {
        match self {
            Self::File(command) => command.check_usage(),
            _ => Ok(()),
        }
    }
}
```

Import `clap::CommandFactory` in `main.rs`.

- [ ] **Step 6: Write the end-to-end tests**

`crates/mindmount-cli/tests/it/cat.rs` (add `mod cat;` to `tests/it/main.rs`):

```rust
use crate::harness::Fs;

#[tokio::test]
async fn several_paths_print_in_order() {
    let fs = Fs::open().await;
    fs.run_stdin(&["put", "-", "/a.md"], b"one\n").await.ok();
    fs.run_stdin(&["put", "-", "/b.md"], b"two\n").await.ok();
    assert_eq!(fs.run(&["cat", "/a.md", "/b.md"]).await.ok().stdout, "one\ntwo\n");
    let json = fs.run(&["--json", "cat", "/a.md", "/b.md"]).await.ok().json();
    assert_eq!(json[0]["content"], "one\n");
    assert_eq!(json[1]["path"], "/b.md");
    assert_eq!(json[1]["size_bytes"], 4);
    assert!(json[1]["etag"].is_string());
}

#[tokio::test]
async fn a_missing_path_is_reported_and_the_others_still_print() {
    let fs = Fs::open().await;
    fs.run_stdin(&["put", "-", "/a.md"], b"one\n").await.ok();
    let ran = fs.run(&["cat", "/missing.md", "/a.md"]).await;
    assert_eq!(ran.code, 1);
    assert_eq!(ran.stdout, "one\n");
    assert!(ran.stderr.starts_with("not_found: "), "{}", ran.stderr);
    let json = fs.run(&["--json", "cat", "/missing.md", "/a.md"]).await;
    assert_eq!(json.code, 1);
    assert_eq!(json.json().as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn at_reads_a_snapshot() {
    let fs = Fs::open().await;
    // Snapshots are kept only under an anchor that turns them on; the admin API is used
    // directly here because `anchor set` arrives in Task 7.
    fs.server
        .client()
        .put_anchor(&mindmount_proto::api::PutAnchorRequest {
            path: mindmount_testkit::p("/n"),
            snapshots: Some(true),
        })
        .await
        .unwrap();
    fs.run_stdin(&["put", "-", "/n/plan.md"], b"first\n").await.ok();
    fs.run_stdin(&["put", "-", "/n/plan.md"], b"second\n").await.ok();
    let versions = fs
        .server
        .client()
        .versions(&mindmount_testkit::p("/n/plan.md"))
        .await
        .unwrap();
    let oldest = versions.versions.last().unwrap().change_id.to_string();
    let text = fs.run(&["cat", "--at", &oldest, "/n/plan.md"]).await.ok();
    assert_eq!(text.stdout, "first\n");
    let json = fs.run(&["--json", "cat", "--at", &oldest, "/n/plan.md"]).await.ok();
    assert_eq!(json.json()["content"], "first\n");
}

#[tokio::test]
async fn at_with_two_paths_is_a_usage_error() {
    let fs = Fs::open().await;
    let ran = fs.run(&["cat", "--at", "1", "/a.md", "/b.md"]).await;
    assert_eq!(ran.code, 2);
}

#[tokio::test]
async fn binary_content_is_base64_in_json() {
    let fs = Fs::open().await;
    fs.run_stdin(&["put", "-", "/bin.dat"], &[0xff, 0x00, 0x10]).await.ok();
    let raw = fs.run(&["cat", "/bin.dat"]).await.ok();
    assert_eq!(raw.stdout_bytes, [0xff, 0x00, 0x10]);
    let json = fs.run(&["--json", "cat", "/bin.dat"]).await.ok().json();
    assert_eq!(json["content_base64"], "/wAQ");
}
```

Add `mindmount-proto = { path = "../mindmount-proto" }` to the CLI's `[dev-dependencies]` only if the tests cannot reach `mindmount_proto` (it is a normal dependency of the CLI crate, which integration tests can use, so this should not be needed).

- [ ] **Step 7: Run them**

Run: `cargo test -p mindmount-cli`
Expected: all PASS (unit and `--test it`).

- [ ] **Step 8: Lint and commit**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`

```bash
git add crates/mindmount-cli/src/commands/cat.rs crates/mindmount-cli/src/commands/files.rs \
  crates/mindmount-cli/src/commands/mod.rs crates/mindmount-cli/src/main.rs \
  crates/mindmount-cli/tests/it/cat.rs crates/mindmount-cli/tests/it/main.rs
git commit -m "feat(cli): cat several paths, --at snapshots, and a JSON object per file

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 6: `stat`, `tree`, `rm -r`, `edit`, `meta set`, `lookup`, `versions`, `restore`

**Files:**
- Modify: `crates/mindmount-cli/src/commands/files.rs`, `history.rs`
- Create: `crates/mindmount-cli/tests/it/files.rs`; Modify: `tests/it/main.rs`

**Interfaces:**
- Consumes: Task 1–2 client methods; `Written`, `Done`, `Text`, `Printer`.
- Produces: `Text` impls for `EntryMeta`, `TreeResponse`, `DeleteFolderResponse`, `LookupResponse`, `VersionsResponse` (used again by Task 7 for `EntryMeta`).

- [ ] **Step 1: Write the unit tests for the new text forms**

In `files.rs` tests:

```rust
    #[test]
    fn stat_prints_one_field_per_line_and_skips_unset_ones() {
        let mut entry = EntryMeta::implicit_dir(FsPath::parse("/d").unwrap(), true);
        entry.implicit = false;
        let text = crate::output::tests::printed(false, &entry);
        assert!(text.starts_with("path\t/d\nkind\tdir\n"), "{text}");
        assert!(!text.contains("version"), "{text}");
    }

    #[test]
    fn tree_indents_by_depth_and_marks_folders() {
        let tree: TreeResponse = serde_json::from_value(serde_json::json!({
            "entries": [
                {"path": "/t/a.md", "kind": "file", "implicit": false, "depth": 1,
                 "link_target": null, "size_bytes": 1},
                {"path": "/t/sub", "kind": "dir", "implicit": true, "depth": 1,
                 "link_target": null, "size_bytes": null},
                {"path": "/t/sub/b.md", "kind": "file", "implicit": false, "depth": 2,
                 "link_target": null, "size_bytes": 1}
            ],
            "more": [], "complete": true, "truncated_reason": null
        }))
        .unwrap();
        assert_eq!(
            crate::output::tests::printed(false, &tree),
            "a.md\nsub/\n  b.md\n"
        );
    }
```

Use the serde names of `NodeKind` that `EntryMeta` JSON uses (check `types.rs`: `rename_all`); adjust `"file"`/`"dir"` if they differ.

- [ ] **Step 2: Run to see them fail**

Run: `cargo test -p mindmount-cli files::tests`
Expected: FAIL to compile (`Text` not implemented for `EntryMeta`, `TreeResponse`).

- [ ] **Step 3: Implement the commands and text forms**

Add to `FileCommand` in `files.rs` (keep existing variants; change `Rm`):

```rust
    /// Show an entry's metadata.
    Stat { path: FsPath },
    /// Walk a folder breadth-first.
    Tree {
        path: FsPath,
        /// How many levels to descend.
        #[arg(short = 'L')]
        depth: Option<u32>,
        /// Children listed per folder before it is cut.
        #[arg(long)]
        per_dir: Option<usize>,
        /// Entries in total.
        #[arg(short = 'n')]
        limit: Option<usize>,
    },
    /// Replace text in a file: once, or every occurrence with --all.
    Edit {
        path: FsPath,
        #[arg(long)]
        old: String,
        #[arg(long)]
        new: String,
        #[arg(long = "all")]
        replace_all: bool,
        /// Edit only while the file is at this version.
        #[arg(long)]
        if_version: Option<i64>,
    },
    /// Delete a file, or a folder and everything under it with -r.
    Rm {
        path: FsPath,
        #[arg(short = 'r')]
        recursive: bool,
    },
    /// Set an entry's metadata JSON (read it with `stat`).
    Meta {
        #[command(subcommand)]
        command: MetaCommand,
    },
    /// Find entries by node id or external key.
    #[command(group(clap::ArgGroup::new("by").required(true).multiple(true).args(["ids", "keys"])))]
    Lookup {
        #[arg(long = "id")]
        ids: Vec<Uuid>,
        #[arg(long = "key")]
        keys: Vec<String>,
    },
```

```rust
#[derive(Subcommand)]
pub enum MetaCommand {
    /// Replace the metadata JSON.
    Set {
        path: FsPath,
        #[arg(value_parser = parse_json)]
        json: serde_json::Value,
        #[arg(long)]
        if_version: Option<i64>,
    },
}

fn parse_json(raw: &str) -> Result<serde_json::Value, String> {
    serde_json::from_str(raw).map_err(|error| format!("not JSON: {error}"))
}
```

Imports to add: `mindmount_client::Uuid`, `mindmount_proto::api::{DeleteFolderResponse, EditRequest, LookupRequest, LookupResponse, SetMetadataRequest, TreeResponse}`, `mindmount_proto::types::EntryMeta`, `mindmount_proto::wire::TreeQuery`.

Arms:

```rust
            Self::Stat { path } => printer.print(&client.stat(&path).await?),
            Self::Tree {
                path,
                depth,
                per_dir,
                limit,
            } => {
                let query = TreeQuery {
                    path: path.as_str().to_owned(),
                    depth,
                    per_dir,
                    limit,
                };
                printer.print(&client.tree(&query).await?)
            }
            Self::Edit {
                path,
                old,
                new,
                replace_all,
                if_version,
            } => {
                let request = EditRequest {
                    path,
                    old,
                    new,
                    replace_all,
                    if_version,
                };
                printer.print(&Written(client.edit(&request).await?))
            }
            Self::Rm {
                path,
                recursive: false,
            } => {
                client.delete(&path).await?;
                printer.print(&Done::Deleted(path))
            }
            Self::Rm {
                path,
                recursive: true,
            } => printer.print(&client.delete_folder(&path).await?),
            Self::Meta {
                command:
                    MetaCommand::Set {
                        path,
                        json,
                        if_version,
                    },
            } => {
                let request = SetMetadataRequest {
                    path,
                    metadata: json,
                    if_version,
                };
                printer.print(&Written(client.set_metadata(&request).await?))
            }
            Self::Lookup { ids, keys } => {
                let request = LookupRequest {
                    node_ids: (!ids.is_empty()).then_some(ids),
                    external_keys: (!keys.is_empty()).then_some(keys),
                };
                printer.print(&client.lookup(&request).await?)
            }
```

Text forms (in `files.rs`):

```rust
impl Text for EntryMeta {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        writeln!(out, "path\t{}", self.path)?;
        writeln!(out, "kind\t{}", self.kind.as_str())?;
        let optional: [(&str, Option<String>); 12] = [
            ("size_bytes", self.size_bytes.map(|v| v.to_string())),
            ("version", self.version.map(|v| v.to_string())),
            ("etag", self.etag.clone()),
            ("media_type", self.media_type.clone()),
            ("content_sha256", self.content_sha256.clone()),
            ("created_at", self.created_at.map(|t| t.to_rfc3339())),
            ("created_by", self.created_by.clone()),
            ("modified_at", self.modified_at.map(|t| t.to_rfc3339())),
            ("modified_by", self.modified_by.clone()),
            ("node_id", self.node_id.map(|id| id.to_string())),
            ("link_target", self.link_target.as_ref().map(ToString::to_string)),
            ("metadata", self.metadata.as_ref().map(ToString::to_string)),
        ];
        for (name, value) in optional {
            if let Some(value) = value {
                writeln!(out, "{name}\t{value}")?;
            }
        }
        writeln!(out, "implicit\t{}", self.implicit)?;
        writeln!(out, "can_write\t{}", self.can_write)
    }
}

impl Text for TreeResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for entry in &self.entries {
            let indent = TREE_INDENT.repeat(entry.depth.saturating_sub(1) as usize);
            let name = entry.path.name();
            match (&entry.link_target, entry.kind) {
                (Some(target), _) => writeln!(out, "{indent}{name} -> {target}")?,
                (None, NodeKind::Dir) => writeln!(out, "{indent}{name}/")?,
                (None, _) => writeln!(out, "{indent}{name}")?,
            }
        }
        for folder in &self.more {
            eprintln!("{folder}: more entries than --per-dir");
        }
        if let Some(reason) = self.truncated_reason {
            eprintln!("results truncated: {reason:?}");
        }
        Ok(())
    }
}

const TREE_INDENT: &str = "  ";

impl Text for DeleteFolderResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        writeln!(out, "deleted {} file(s)", self.deleted)
    }
}

impl Text for LookupResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for entry in &self.entries {
            let size = entry.size_bytes.map_or("-".into(), |s| s.to_string());
            writeln!(out, "{}\t{size}\t{}", entry.kind.as_str(), entry.path)?;
        }
        Ok(())
    }
}
```

Check `NodeKind`'s variants in `crates/mindmount-proto/src/types.rs:15` (`Dir`, `File`, `Link` expected) and `FsPath::name()` exists (`path.rs`); use the actual names. Remove the now-unused `MetaCommand` import warnings.

In `history.rs`, add:

```rust
    /// List a file's snapshots, newest first (needs an anchor with snapshots on).
    Versions { path: FsPath },
    /// Write a snapshot back, to its file's path or --to.
    Restore {
        change_id: i64,
        #[arg(long)]
        to: Option<FsPath>,
        /// Restore only while the destination is at this version.
        #[arg(long)]
        if_version: Option<i64>,
    },
```

```rust
            Self::Versions { path } => printer.print(&client.versions(&path).await?),
            Self::Restore {
                change_id,
                to,
                if_version,
            } => {
                let request = RestoreRequest {
                    change_id,
                    path: to,
                    if_version,
                };
                printer.print(&Written(client.restore(&request).await?))
            }
```

```rust
impl Text for VersionsResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        for version in &self.versions {
            writeln!(
                out,
                "{}\t{}\t{}\t{}\t{}",
                version.change_id,
                version.op.as_str(),
                version.created_at.to_rfc3339(),
                version.actor,
                version.size_bytes
            )?;
        }
        Ok(())
    }
}
```

(imports: `mindmount_proto::api::{RestoreRequest, VersionsResponse}`, `crate::output::Written`.)

- [ ] **Step 4: Run the unit tests**

Run: `cargo test -p mindmount-cli`
Expected: PASS.

- [ ] **Step 5: Write the end-to-end tests**

`crates/mindmount-cli/tests/it/files.rs` (add `mod files;` to `tests/it/main.rs`):

```rust
use crate::harness::Fs;

#[tokio::test]
async fn stat_and_meta_set() {
    let fs = Fs::open().await;
    fs.run_stdin(&["put", "-", "/a.md"], b"x").await.ok();
    let set = fs.run(&["meta", "set", "/a.md", r#"{"owner":"bob"}"#]).await.ok();
    assert!(set.stdout.starts_with("/a.md (version"), "{}", set.stdout);
    let text = fs.run(&["stat", "/a.md"]).await.ok().stdout;
    assert!(text.contains("metadata\t{\"owner\":\"bob\"}"), "{text}");
    let json = fs.run(&["--json", "stat", "/a.md"]).await.ok().json();
    assert_eq!(json["metadata"]["owner"], "bob");
    assert_eq!(fs.run(&["meta", "set", "/a.md", "not json"]).await.code, 2);
}

#[tokio::test]
async fn tree_text_and_json() {
    let fs = Fs::open().await;
    fs.run_stdin(&["put", "-", "/t/a.md"], b"a").await.ok();
    fs.run_stdin(&["put", "-", "/t/sub/b.md"], b"b").await.ok();
    assert_eq!(fs.run(&["tree", "/t"]).await.ok().stdout, "a.md\nsub/\n  b.md\n");
    let json = fs.run(&["--json", "tree", "-L", "1", "/t"]).await.ok().json();
    assert_eq!(json["entries"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn rm_r_deletes_a_folder_in_one_request() {
    let fs = Fs::open().await;
    fs.run_stdin(&["put", "-", "/d/a.md"], b"a").await.ok();
    fs.run_stdin(&["put", "-", "/d/e/b.md"], b"b").await.ok();
    assert_eq!(fs.run(&["rm", "/d"]).await.code, 1, "plain rm refuses a folder");
    assert_eq!(fs.run(&["rm", "-r", "/d"]).await.ok().stdout, "deleted 2 file(s)\n");
    assert_eq!(fs.run(&["ls", "/"]).await.ok().stdout, "");
}

#[tokio::test]
async fn edit_replaces_text() {
    let fs = Fs::open().await;
    fs.run_stdin(&["put", "-", "/e.md"], b"a a").await.ok();
    fs.run(&["edit", "/e.md", "--old", "a", "--new", "b", "--all"]).await.ok();
    assert_eq!(fs.run(&["cat", "/e.md"]).await.ok().stdout, "b b");
}

#[tokio::test]
async fn lookup_by_id() {
    let fs = Fs::open().await;
    let put = fs.run_stdin(&["--json", "put", "-", "/l.md"], b"x").await.ok().json();
    let id = put["node_id"].as_str().unwrap().to_owned();
    let found = fs.run(&["lookup", "--id", &id]).await.ok().stdout;
    assert_eq!(found, "file\t1\t/l.md\n");
    assert_eq!(fs.run(&["lookup"]).await.code, 2, "--id or --key is required");
}

#[tokio::test]
async fn versions_and_restore() {
    let fs = Fs::open().await;
    fs.server
        .client()
        .put_anchor(&mindmount_proto::api::PutAnchorRequest {
            path: mindmount_testkit::p("/n"),
            snapshots: Some(true),
        })
        .await
        .unwrap();
    fs.run_stdin(&["put", "-", "/n/p.md"], b"first").await.ok();
    fs.run_stdin(&["put", "-", "/n/p.md"], b"second").await.ok();
    let versions = fs.run(&["--json", "versions", "/n/p.md"]).await.ok().json();
    let all = versions["versions"].as_array().unwrap();
    let oldest = all.last().unwrap()["change_id"].to_string();
    assert_eq!(fs.run(&["versions", "/n/p.md"]).await.ok().stdout.lines().count(), all.len());
    fs.run(&["restore", &oldest]).await.ok();
    assert_eq!(fs.run(&["cat", "/n/p.md"]).await.ok().stdout, "first");
}
```

Note: `rm` of a folder answers `is_a_directory`, exit 1; the assertion documents that `-r` is required.

- [ ] **Step 6: Run them**

Run: `cargo test -p mindmount-cli`
Expected: all PASS.

- [ ] **Step 7: Lint and commit**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`

```bash
git add crates/mindmount-cli/src/commands/files.rs crates/mindmount-cli/src/commands/history.rs \
  crates/mindmount-cli/tests/it/files.rs crates/mindmount-cli/tests/it/main.rs
git commit -m "feat(cli): stat, tree, rm -r, edit, meta set, lookup, versions and restore

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 7: Administration: `ln`, `acl`, `anchor`, `settings`

**Files:**
- Create: `crates/mindmount-cli/src/commands/acl_entry.rs`, `settings.rs`, `admin.rs`
- Modify: `crates/mindmount-cli/src/commands/mod.rs`, `crates/mindmount-cli/src/main.rs`
- Create: `crates/mindmount-cli/tests/it/admin.rs`; Modify: `tests/it/main.rs`

**Interfaces:**
- Consumes: Task 1–2 client methods; `Done`, `Text`, `Printer`; `impl Text for EntryMeta` (Task 6).
- Produces:
  ```rust
  pub struct AclEntryArg(pub AclEntry);                   // FromStr: "user:bob=rw"
  pub enum SettingAssignment { InlineTextMaxBytes(Option<usize>), SnapshotRetentionDays(Option<u32>), SnapshotKeepLast(Option<u32>) }
  impl SettingAssignment { pub fn apply(&self, settings: &mut TenantSettings) }   // FromStr: "key=value" | "key=default"
  pub enum AdminCommand { Ln{..}, Acl{..}, Anchor{..}, Settings{..} }            // Subcommand + Respond + check_usage
  ```

- [ ] **Step 1: Write the parsing unit tests**

`crates/mindmount-cli/src/commands/acl_entry.rs` tests:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(raw: &str) -> AclEntry {
        raw.parse::<AclEntryArg>().unwrap().0
    }

    #[test]
    fn principals_and_access_parse() {
        let bob = parsed("user:bob=rw");
        assert_eq!(bob.principal_type, PrincipalType::User);
        assert_eq!(bob.principal_id, "bob");
        assert!(bob.can_read && bob.can_write);
        let eng = parsed("group:eng=r");
        assert_eq!(eng.principal_type, PrincipalType::Group);
        assert!(eng.can_read && !eng.can_write);
        let everyone = parsed("tenant:*=rw");
        assert_eq!(everyone.principal_type, PrincipalType::Tenant);
        assert_eq!(everyone.principal_id, "*");
    }

    #[test]
    fn malformed_entries_are_rejected() {
        for raw in ["user:=r", "tenant:acme=r", "user:bob=w", "user:bob", "bob=rw", "role:x=r"] {
            assert!(raw.parse::<AclEntryArg>().is_err(), "{raw} was accepted");
        }
    }
}
```

`crates/mindmount-cli/src/commands/settings.rs` tests:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_set_changes_only_its_key() {
        let mut settings = TenantSettings {
            inline_text_max_bytes: None,
            snapshot_retention_days: Some(365),
            snapshot_keep_last: Some(50),
        };
        "snapshot_keep_last=10"
            .parse::<SettingAssignment>()
            .unwrap()
            .apply(&mut settings);
        assert_eq!(settings.snapshot_keep_last, Some(10));
        assert_eq!(settings.snapshot_retention_days, Some(365));
    }

    #[test]
    fn default_clears_an_override() {
        let mut settings = TenantSettings {
            snapshot_retention_days: Some(365),
            ..TenantSettings::default()
        };
        "snapshot_retention_days=default"
            .parse::<SettingAssignment>()
            .unwrap()
            .apply(&mut settings);
        assert_eq!(settings.snapshot_retention_days, None);
    }

    #[test]
    fn unknown_keys_and_bad_values_are_rejected() {
        for raw in ["snapshot_keep=1", "snapshot_keep_last=-1", "snapshot_keep_last", "inline_text_max_bytes=lots"] {
            assert!(raw.parse::<SettingAssignment>().is_err(), "{raw} was accepted");
        }
    }
}
```

- [ ] **Step 2: Run to see them fail**

Add `mod acl_entry; mod settings;` to `commands/mod.rs`.
Run: `cargo test -p mindmount-cli acl_entry settings`
Expected: FAIL to compile.

- [ ] **Step 3: Implement the parsers**

`acl_entry.rs` (above its tests):

```rust
//! `<principal>=<access>`: `user:bob=rw`, `group:eng=r`, `tenant:*=rw`.

use std::str::FromStr;

use mindmount_proto::api::{AclEntry, PrincipalType};

/// The one principal id `tenant` takes: everyone in the tenant.
const EVERYONE: &str = "*";

const EXPECTED: &str = "expected <principal>=<access>: user:<id>, group:<id> or tenant:* \
                        with r or rw (a write needs read, so there is no w alone)";

/// One ACL entry as typed on the command line.
#[derive(Debug, Clone)]
pub struct AclEntryArg(pub AclEntry);

impl FromStr for AclEntryArg {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let invalid = || format!("{EXPECTED}; got {raw:?}");
        let (principal, access) = raw.split_once('=').ok_or_else(invalid)?;
        let (can_read, can_write) = match access {
            "r" => (true, false),
            "rw" => (true, true),
            _ => return Err(invalid()),
        };
        let (principal_type, principal_id) = match principal.split_once(':') {
            Some(("user", id)) if !id.is_empty() => (PrincipalType::User, id),
            Some(("group", id)) if !id.is_empty() => (PrincipalType::Group, id),
            Some(("tenant", EVERYONE)) => (PrincipalType::Tenant, EVERYONE),
            _ => return Err(invalid()),
        };
        Ok(Self(AclEntry {
            principal_type,
            principal_id: principal_id.to_owned(),
            can_read,
            can_write,
        }))
    }
}

/// `user:bob\trw`: the entry as `acl get` prints it.
pub fn entry_line(entry: &AclEntry) -> String {
    let access = match (entry.can_read, entry.can_write) {
        (true, true) => "rw",
        (true, false) => "r",
        (false, true) => "w",
        (false, false) => "-",
    };
    format!(
        "{}:{}\t{access}",
        entry.principal_type.as_str(),
        entry.principal_id
    )
}
```

`settings.rs` (above its tests):

```rust
//! `settings set key=value`: one tenant setting, or `key=default` to clear its override.

use std::str::FromStr;

use mindmount_proto::api::TenantSettings;

/// The value that clears an override, so the server default applies again.
const DEFAULT_VALUE: &str = "default";

/// One `key=value` of `settings set`, parsed and range-checked before any request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingAssignment {
    InlineTextMaxBytes(Option<usize>),
    SnapshotRetentionDays(Option<u32>),
    SnapshotKeepLast(Option<u32>),
}

impl SettingAssignment {
    pub fn apply(&self, settings: &mut TenantSettings) {
        match *self {
            Self::InlineTextMaxBytes(value) => settings.inline_text_max_bytes = value,
            Self::SnapshotRetentionDays(value) => settings.snapshot_retention_days = value,
            Self::SnapshotKeepLast(value) => settings.snapshot_keep_last = value,
        }
    }
}

fn value<T: FromStr>(key: &str, raw: &str) -> Result<Option<T>, String> {
    if raw == DEFAULT_VALUE {
        return Ok(None);
    }
    raw.parse()
        .map(Some)
        .map_err(|_| format!("{key}: expected a non-negative number or {DEFAULT_VALUE}, got {raw:?}"))
}

impl FromStr for SettingAssignment {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let (key, raw_value) = raw
            .split_once('=')
            .ok_or_else(|| format!("expected key=value, got {raw:?}"))?;
        match key {
            "inline_text_max_bytes" => Ok(Self::InlineTextMaxBytes(value(key, raw_value)?)),
            "snapshot_retention_days" => Ok(Self::SnapshotRetentionDays(value(key, raw_value)?)),
            "snapshot_keep_last" => Ok(Self::SnapshotKeepLast(value(key, raw_value)?)),
            _ => Err(format!(
                "unknown setting {key:?}; known: inline_text_max_bytes, \
                 snapshot_retention_days, snapshot_keep_last"
            )),
        }
    }
}
```

- [ ] **Step 4: Run the parser tests**

Run: `cargo test -p mindmount-cli acl_entry settings`
Expected: PASS.

- [ ] **Step 5: Implement `admin.rs`**

```rust
//! Administration: links, ACLs, anchors and tenant settings (`fs:admin`, except
//! `acl readable`).

use std::io::{self, Write};

use mindmount_client::Client;
use mindmount_proto::api::{
    AclResponse, CreateLinkRequest, PutAnchorRequest, ReadableIdsResponse, SetAclRequest,
    TenantSettings,
};
use mindmount_proto::path::FsPath;
use clap::{Subcommand, ValueEnum};

use super::Respond;
use super::acl_entry::{AclEntryArg, entry_line};
use super::settings::SettingAssignment;
use crate::output::{Done, Printer, Text};

#[derive(Subcommand)]
pub enum AdminCommand {
    /// Create a link (target first, as Unix ln), or delete one with -d.
    Ln {
        /// Let tree, glob and grep descend into the link.
        #[arg(long, conflicts_with = "delete")]
        traverse: bool,
        /// Delete the link at the one path given.
        #[arg(short = 'd', long = "delete")]
        delete: bool,
        /// `<target> <link>`, or `<link>` with -d.
        #[arg(required = true, num_args = 1..=2)]
        paths: Vec<FsPath>,
    },
    /// Read and change ACLs.
    Acl {
        #[command(subcommand)]
        command: AclCommand,
    },
    /// Make a folder an anchor (for snapshots), or remove one.
    Anchor {
        #[command(subcommand)]
        command: AnchorCommand,
    },
    /// Tenant settings.
    Settings {
        #[command(subcommand)]
        command: SettingsCommand,
    },
}

#[derive(Subcommand)]
pub enum AclCommand {
    /// Show the ACL that governs a path: its carrier and entries.
    Get { path: FsPath },
    /// Replace a path's entries (none: admin only), e.g. user:bob=rw group:eng=r tenant:*=r.
    Set { path: FsPath, entries: Vec<AclEntryArg> },
    /// Remove a path's own entries: it inherits from its parent again.
    Clear { path: FsPath },
    /// The ACL carriers you can read.
    Readable,
}

#[derive(Subcommand)]
pub enum AnchorCommand {
    /// Create or update an anchor.
    Set {
        path: FsPath,
        #[arg(long, value_enum, default_value_t = Snapshots::Inherit)]
        snapshots: Snapshots,
    },
    /// Remove an anchor.
    Rm { path: FsPath },
}

#[derive(Subcommand)]
pub enum SettingsCommand {
    /// Show the tenant's overrides (unset: the server default applies).
    Get,
    /// Change only the named settings; key=default clears an override.
    Set {
        #[arg(required = true)]
        assignments: Vec<SettingAssignment>,
    },
}

/// An anchor's snapshot policy for its subtree.
#[derive(Clone, Copy, ValueEnum)]
pub enum Snapshots {
    On,
    Off,
    Inherit,
}

impl Snapshots {
    fn policy(self) -> Option<bool> {
        match self {
            Self::On => Some(true),
            Self::Off => Some(false),
            Self::Inherit => None,
        }
    }
}

impl AdminCommand {
    /// Rules clap cannot express. A violation is a usage error (exit 2).
    pub fn check_usage(&self) -> Result<(), String> {
        match self {
            Self::Ln { delete: true, paths, .. } if paths.len() != 1 => {
                Err("ln -d takes the one link to delete".into())
            }
            Self::Ln { delete: false, paths, .. } if paths.len() != 2 => {
                Err("ln takes <target> <link>".into())
            }
            _ => Ok(()),
        }
    }
}

impl Respond for AdminCommand {
    async fn respond(self, client: &Client, printer: &Printer) -> anyhow::Result<()> {
        match self {
            Self::Ln {
                delete: true,
                mut paths,
                ..
            } => {
                let link = paths.remove(0);
                client.delete_link(&link).await?;
                printer.print(&Done::Unlinked(link))
            }
            Self::Ln {
                traverse, paths, ..
            } => {
                let [target, link] = <[FsPath; 2]>::try_from(paths)
                    .map_err(|_| anyhow::anyhow!("ln takes <target> <link>"))?;
                let request = CreateLinkRequest {
                    path: link,
                    target,
                    traverse,
                };
                printer.print(&client.create_link(&request).await?)
            }
            Self::Acl { command } => match command {
                AclCommand::Get { path } => printer.print(&client.acl(&path).await?),
                AclCommand::Set { path, entries } => {
                    let request = SetAclRequest {
                        path,
                        entries: entries.into_iter().map(|entry| entry.0).collect(),
                    };
                    printer.print(&client.set_acl(&request).await?)
                }
                AclCommand::Clear { path } => {
                    client.clear_acl(&path).await?;
                    printer.print(&Done::AclCleared(path))
                }
                AclCommand::Readable => printer.print(&client.readable_ids().await?),
            },
            Self::Anchor { command } => match command {
                AnchorCommand::Set { path, snapshots } => {
                    let request = PutAnchorRequest {
                        path,
                        snapshots: snapshots.policy(),
                    };
                    printer.print(&client.put_anchor(&request).await?)
                }
                AnchorCommand::Rm { path } => {
                    client.delete_anchor(&path).await?;
                    printer.print(&Done::AnchorRemoved(path))
                }
            },
            Self::Settings { command } => match command {
                SettingsCommand::Get => printer.print(&client.tenant_settings().await?),
                SettingsCommand::Set { assignments } => {
                    // A PUT replaces every setting, so start from the current ones: sending
                    // only the named keys would reset the rest, and a reset retention can
                    // let the next pruning delete snapshots.
                    let mut settings = client.tenant_settings().await?;
                    for assignment in &assignments {
                        assignment.apply(&mut settings);
                    }
                    printer.print(&client.set_tenant_settings(&settings).await?)
                }
            },
        }
    }
}

impl Text for AclResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        let origin = if self.explicit { "explicit" } else { "inherited" };
        writeln!(out, "carrier\t{}\t{origin}", self.carrier_path)?;
        for entry in &self.entries {
            writeln!(out, "{}", entry_line(entry))?;
        }
        Ok(())
    }
}

impl Text for ReadableIdsResponse {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        if self.all {
            return writeln!(out, "all");
        }
        for id in &self.ids {
            writeln!(out, "{id}")?;
        }
        if let Some(paths) = &self.paths {
            let shown: Vec<String> = paths.iter().map(ToString::to_string).collect();
            writeln!(out, "paths\t{}", shown.join(" "))?;
        }
        Ok(())
    }
}

impl Text for TenantSettings {
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        let shown = |value: Option<String>| value.unwrap_or_else(|| "default".into());
        writeln!(
            out,
            "inline_text_max_bytes\t{}",
            shown(self.inline_text_max_bytes.map(|v| v.to_string()))
        )?;
        writeln!(
            out,
            "snapshot_retention_days\t{}",
            shown(self.snapshot_retention_days.map(|v| v.to_string()))
        )?;
        writeln!(
            out,
            "snapshot_keep_last\t{}",
            shown(self.snapshot_keep_last.map(|v| v.to_string()))
        )
    }
}
```

`ln` with `-d` reads `paths` as `<link>`: clap's `num_args = 1..=2` lets both forms parse; `check_usage` rejects the wrong count with exit 2 before any request.

Register in `commands/mod.rs`: `mod admin;` and `pub use admin::AdminCommand;`. In `main.rs` add `#[command(flatten)] Admin(commands::AdminCommand),` to `Command`, `Command::Admin(command) => command.respond(&client, &printer).await,` to `run`, `Command::Admin(_)` to the `unreachable!` arm in `run_local`, and `Self::Admin(command) => command.check_usage(),` to `Command::check_usage`.

Unit test for the ACL text form, in `admin.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acl_get_names_the_carrier_and_lists_entries() {
        let acl: AclResponse = serde_json::from_value(serde_json::json!({
            "path": "/s/a.md", "carrier_path": "/s",
            "carrier_id": "00000000-0000-0000-0000-000000000001", "explicit": false,
            "entries": [{"principal_type": "user", "principal_id": "bob",
                         "can_read": true, "can_write": false}]
        }))
        .unwrap();
        assert_eq!(
            crate::output::tests::printed(false, &acl),
            "carrier\t/s\tinherited\nuser:bob\tr\n"
        );
    }
}
```

- [ ] **Step 6: Write the end-to-end tests (the JWT ACL flow included)**

`crates/mindmount-cli/tests/it/admin.rs` (add `mod admin;` to `tests/it/main.rs`):

```rust
use crate::harness::{ADMIN_SCOPE, Fs, USER_SCOPE};

#[tokio::test]
async fn acl_lock_grant_and_clear_as_seen_by_a_user() {
    let (server, issuer) = Fs::jwt().await;
    let tenant = server.server.tenant.clone();
    let admin = server.as_token(issuer.token(&tenant, "admin", ADMIN_SCOPE));
    let bob = server.as_token(issuer.token(&tenant, "bob", USER_SCOPE));
    admin.run_stdin(&["put", "-", "/secret/plan.md"], b"plan").await.ok();
    assert_eq!(bob.run(&["cat", "/secret/plan.md"]).await.ok().stdout, "plan");

    admin.run(&["acl", "set", "/secret"]).await.ok();
    assert_eq!(bob.run(&["cat", "/secret/plan.md"]).await.code, 1);

    let granted = admin.run(&["acl", "set", "/secret", "user:bob=r"]).await.ok();
    assert_eq!(granted.stdout, "carrier\t/secret\texplicit\nuser:bob\tr\n");
    assert_eq!(bob.run(&["cat", "/secret/plan.md"]).await.ok().stdout, "plan");
    let refused = bob.run_stdin(&["put", "-", "/secret/plan.md"], b"x").await;
    assert_eq!(refused.code, 1);
    assert!(refused.stderr.starts_with("forbidden: "), "{}", refused.stderr);

    admin.run(&["acl", "clear", "/secret"]).await.ok();
    let inherited = admin.run(&["--json", "acl", "get", "/secret/plan.md"]).await.ok().json();
    assert_eq!(inherited["carrier_path"], "/");
    assert_eq!(bob.run(&["acl", "get", "/secret"]).await.code, 1, "acl get needs fs:admin");
    assert_eq!(bob.run(&["acl", "readable"]).await.code, 0, "acl readable needs only fs:read");
}

#[tokio::test]
async fn a_bad_acl_entry_is_a_usage_error() {
    let fs = Fs::open().await;
    let ran = fs.run(&["acl", "set", "/x", "user:bob=w"]).await;
    assert_eq!(ran.code, 2);
    assert!(ran.stderr.contains("expected <principal>=<access>"), "{}", ran.stderr);
}

#[tokio::test]
async fn ln_creates_and_deletes_a_link() {
    let fs = Fs::open().await;
    fs.run_stdin(&["put", "-", "/target/a.md"], b"x").await.ok();
    let link = fs.run(&["--json", "ln", "/target", "/shortcut"]).await.ok().json();
    assert_eq!(link["link_target"], "/target");
    assert_eq!(fs.run(&["cat", "/shortcut/a.md"]).await.ok().stdout, "x");
    let removed = fs.run(&["--json", "ln", "-d", "/shortcut"]).await.ok().json();
    assert_eq!(removed, serde_json::json!({"unlinked": "/shortcut"}));
    assert_eq!(fs.run(&["ln", "/only-one"]).await.code, 2);
    assert_eq!(fs.run(&["ln", "-d", "/a", "/b"]).await.code, 2);
}

#[tokio::test]
async fn anchor_set_turns_snapshots_on() {
    let fs = Fs::open().await;
    fs.run(&["anchor", "set", "/n", "--snapshots", "on"]).await.ok();
    fs.run_stdin(&["put", "-", "/n/p.md"], b"one").await.ok();
    fs.run_stdin(&["put", "-", "/n/p.md"], b"two").await.ok();
    let versions = fs.run(&["--json", "versions", "/n/p.md"]).await.ok().json();
    assert!(!versions["versions"].as_array().unwrap().is_empty());
    let removed = fs.run(&["--json", "anchor", "rm", "/n"]).await.ok().json();
    assert_eq!(removed, serde_json::json!({"anchor_removed": "/n"}));
}

#[tokio::test]
async fn settings_set_keeps_the_keys_it_was_not_given() {
    let fs = Fs::open().await;
    fs.run(&["settings", "set", "snapshot_retention_days=365", "snapshot_keep_last=50"])
        .await
        .ok();
    fs.run(&["settings", "set", "snapshot_keep_last=10"]).await.ok();
    let settings = fs.run(&["--json", "settings", "get"]).await.ok().json();
    assert_eq!(settings["snapshot_retention_days"], 365);
    assert_eq!(settings["snapshot_keep_last"], 10);

    fs.run(&["settings", "set", "snapshot_retention_days=default"]).await.ok();
    let text = fs.run(&["settings", "get"]).await.ok().stdout;
    assert!(text.contains("snapshot_retention_days\tdefault\n"), "{text}");
    assert!(text.contains("snapshot_keep_last\t10\n"), "{text}");
    assert_eq!(fs.run(&["settings", "set", "nope=1"]).await.code, 2);
}
```

If the root's `acl get` in JWT mode needs the admin's `paths`-free token (it does: no `paths` claim is minted), nothing else is needed. If `cat` of a locked file answers `not_found` rather than `forbidden`, the `code == 1` assertion still holds (no existence leaks).

- [ ] **Step 7: Run them**

Run: `cargo test -p mindmount-cli`
Expected: all PASS.

- [ ] **Step 8: Lint and commit**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings`

```bash
git add crates/mindmount-cli/src/commands/acl_entry.rs crates/mindmount-cli/src/commands/settings.rs \
  crates/mindmount-cli/src/commands/admin.rs crates/mindmount-cli/src/commands/mod.rs \
  crates/mindmount-cli/src/main.rs crates/mindmount-cli/tests/it/admin.rs \
  crates/mindmount-cli/tests/it/main.rs
git commit -m "feat(cli): ln, acl, anchor and settings commands

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 8: README CLI section and full verification

**Files:**
- Modify: `README.md` (new "CLI" section after "Development tokens"; the `PUT /v1/acl` mention near line 80)

- [ ] **Step 1: Write the README section**

Add a `## CLI` section after the "Development tokens" section, with:

- one paragraph: the `mindmount` binary talks to the server at `--server` / `MINDMOUNT_SERVER` with `--token` / `MINDMOUNT_TOKEN` (open mode: `--tenant`);
- the three command tables from the spec ("Files and folders", "Search and history", "Administration"), command and one-line meaning (drop the route column or keep it; keep it, agents use it to find the JSON shape in `/v1/openapi.json`);
- the ACL entry syntax with the three examples;
- `--json`: prints the server's response shape; `cat --json` prints `{path, etag, media_type, size_bytes, content | content_base64}`; commands whose route returns nothing print `{"deleted": path}`, `{"unlinked": path}`, `{"acl_cleared": path}`, `{"anchor_removed": path}`;
- exit codes 0, 1, 2 and where errors go (stderr; JSON with `--json` for request errors);
- `settings set` changes only the named keys; `key=default` clears one.

In "Development tokens", replace "until an admin grants access (`PUT /v1/acl`)" with "until an admin grants access (`mindmount acl set`, or `PUT /v1/acl`)". Do not fix the "no ACL entries" sentence: it is a separate backlog item.

- [ ] **Step 2: Run the full checks, one at a time**

```bash
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace            # background run; wait for its completion notice
docker/dev/linux-check.sh         # the CLI with the mount feature, on Linux
```

Expected: all green. `cargo test --workspace` includes the server's `client_routes` and the CLI's `it`.

- [ ] **Step 3: Commit**

```bash
git add README.md
git commit -m "docs(readme): CLI section with commands, ACL entries, --json and exit codes

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```
