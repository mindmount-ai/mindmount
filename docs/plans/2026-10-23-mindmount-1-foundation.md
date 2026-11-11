# mindmount Server, Plan 1 of 3: Foundation and File Storage — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A running `mindmount serve` that stores, serves, lists, and deletes files per tenant, with JWT and open-mode auth, ACL checks, streaming S3 blobs, and an audit row for every change.

**Architecture:** A self-contained Cargo workspace at `apps/mindmount`. `mindmount-proto` holds shared types. `mindmount-server` is an axum app over Postgres (sqlx, row-level security, hash partitions) and S3 (`object_store`). `mindmount-cli` builds the `mindmount` binary. Every request authenticates to a `Caller` and resolves its path through one resolver. It then checks access, and mutates inside one tenant-scoped transaction that also writes the audit row.

**Tech Stack:** Rust (edition 2024), tokio, axum 0.8, sqlx (Postgres), object_store (S3), jsonwebtoken, figment, tower-http, testcontainers (Postgres 16, `adobe/s3mock:4.7.0`), reqwest (tests).

**Spec:** `docs/specs/2026-10-23-mindmount-server-design.md`

**This plan is 1 of 3:**
- **Plan 1 (this one):** workspace, schema, auth, tenancy, resolver, access, blobs, `PUT`/`GET`/`HEAD`/`DELETE` files, `stat`, `list`.
- **Plan 2:** links, anchors, ACL changes, move, delete-folder, edit, metadata, batch read and write, lookup, tenant settings.
- **Plan 3:** tree, glob, grep, history and snapshots API, restore, background jobs, client crate and CLI commands, OpenAPI, metrics and OpenTelemetry, query-plan tests, benchmark harness, CI, README.

Each plan ends with working, tested software.

## Global Constraints

- **Self-contained.** `apps/mindmount` imports nothing from the rest of the repo. No names from any calling platform (org, email, conversation) appear in code.
- **Postgres 16 is the floor; no extensions.** Integration tests run on `postgres:16-alpine`.
- **Object storage is S3-compatible only, behind the `BlobStore` trait.** Local development and tests use `adobe/s3mock:4.7.0`. There is no local-disk backend.
- **The server's database role does not own the tables**, so row-level security applies. Tests connect as a non-superuser login role in the `mindmount_app` group.
- **Every tenant table:**
  - is `PARTITION BY HASH (tenant_id)` with 32 partitions;
  - has every index leading with `tenant_id`;
  - is filtered by row-level security on `mindmount.tenant`.
- **Path and text columns use `COLLATE "C"`.**
- **Query rules under row-level security:**
  - Compare indexed columns only to literals, parameters, scalar subqueries, or columns (for example of an `unnest($n::text[])` of parameters). Never write a computed bound such as `p || '/'` inline: `textcat` is not leakproof, so the index is not used.
  - The ACL filter is `acl_node_id = ANY($n::uuid[])`, never `IN (SELECT …)`.
  - There is no `(tenant_id, acl_node_id)` index.
- **Auth mode:** `MINDMOUNT_AUTH_MODE=jwt|none`, default `jwt`.
- **JWT validation:** algorithms EdDSA, ES256, RS256; `none` is always rejected; HS256 only when configured. `iss`, `aud` and `exp` are required, with 60 s of clock skew allowed.
- **Paths:**
  - Absolute; no `.` or `..`; no empty segments; no NUL; no trailing slash on a file.
  - At most 4,096 bytes; each segment at most 255 bytes.
  - URL segments are percent-encoded UTF-8, decoded exactly once.
- **ETags:** `"{node_id}:{version}"`.
- **Reads run in `Db::tenant_read_tx`** (`REPEATABLE READ, READ ONLY`), so metadata and content come from one snapshot. Writes use `Db::tenant_tx`.
- **`/v1/files` handlers take the path from `OriginalUri` via `path_from_uri`**, never from `Path<String>`, which would decode it a second time.
- **Structural errors name nodes:** a resolver or handler error caused by a node the caller may not see (a file where a folder was expected) carries `.obstructed_by(carrier)`. The concealment middleware then turns it into `not_found` for callers who cannot read that carrier.
- **Dependencies:** add them with `cargo add` so versions resolve to the latest release. Never hand-write a version number.
- **Commit after every task.** Message format: `feat(mindmount): …` / `test(mindmount): …`, ending with the line `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Run commands from `apps/mindmount`** unless a step says otherwise.

## Defaults (from the spec)

| Setting | Default |
|---|---|
| Inline text max | 256 KB (262,144 bytes) |
| Max file size | 5 GiB |
| Upload part size | 8 MiB, at most 2 parts in flight |
| Concurrent large uploads per instance | 32 |
| Link hops when resolving | 8 |
| `list` page | 1,000 max |
| Metadata header / context header | 4 KB / 1 KB, base64 of UTF-8 JSON |

## File Structure

```
apps/mindmount/
├── Cargo.toml                         # workspace
├── rust-toolchain.toml                # stable
├── docker-compose.yml                 # postgres:16-alpine + adobe/s3mock:4.7.0 + mindmount
├── mindmount.example.toml
├── migrations/
│   └── 0001_init.sql                  # full schema (all tables used by plans 1–3)
└── crates/
    ├── mindmount-proto/src/
    │   ├── lib.rs
    │   ├── path.rs                    # FsPath: parse, URL decode/encode, ancestors, ranges
    │   ├── error.rs                   # ErrorCode, ApiError (wire format)
    │   └── types.rs                   # NodeKind, EntryMeta, ListResponse, etag()
    ├── mindmount-server/
    │   ├── src/
    │   │   ├── lib.rs
    │   │   ├── config.rs              # Config, AuthConfig, BlobConfig, Limits (figment)
    │   │   ├── error.rs               # AppError + IntoResponse, request-id task-local
    │   │   ├── db.rs                  # Db pool, tenant_tx(), MIGRATOR
    │   │   ├── auth/
    │   │   │   ├── mod.rs             # Caller, Scopes, Authenticate trait, extractor
    │   │   │   ├── open.rs            # open mode (headers)
    │   │   │   ├── jwt.rs             # JWT verification, issuers, JWKS refresh
    │   │   │   └── dev.rs             # dev key generation + token minting
    │   │   ├── tenancy.rs             # TenantRegistry: implicit creation + root anchor
    │   │   ├── store/
    │   │   │   ├── mod.rs
    │   │   │   ├── node.rs            # NodeRow + column list
    │   │   │   ├── locks.rs           # advisory path locks
    │   │   │   ├── resolver.rs        # resolve(): links, file ancestors, carrier, snapshot policy
    │   │   │   ├── access.rs          # Perm, check(), readable_carrier_ids()
    │   │   │   ├── audit.rs           # record_change(), record_snapshot()
    │   │   │   ├── files.rs           # commit_write(), delete_file(), read helpers
    │   │   │   └── listing.rs         # list_children() skip-scan, stat_implicit()
    │   │   ├── blobs/
    │   │   │   ├── mod.rs             # BlobStore, BlobUpload traits, BlobKey
    │   │   │   └── s3.rs              # S3BlobStore (object_store)
    │   │   ├── ingest.rs              # streaming inline-or-blob ingest with hashing
    │   │   ├── api/
    │   │   │   ├── mod.rs             # router()
    │   │   │   ├── headers.rs         # preconditions, base64 JSON headers, Content-Digest, Range
    │   │   │   ├── files.rs           # GET/HEAD/PUT/DELETE /v1/files/{*path}
    │   │   │   └── browse.rs          # GET /v1/stat, GET /v1/list
    │   │   └── app.rs                 # AppState, build_app(), serve()
    │   └── tests/
    │       ├── common/mod.rs          # containers, TestApp, request helpers
    │       ├── schema.rs
    │       ├── blobs.rs
    │       ├── tenancy.rs
    │       ├── resolver.rs
    │       ├── access.rs
    │       ├── files_write.rs
    │       ├── files_read.rs
    │       ├── browse.rs
    │       └── files_delete.rs
    └── mindmount-cli/src/main.rs       # `mindmount serve | migrate | keys generate | token mint`
```

---

### Task 1: Workspace and `FsPath`

**Files:**
- Create: `apps/mindmount/Cargo.toml`, `apps/mindmount/rust-toolchain.toml`, `apps/mindmount/.gitignore`
- Create: `apps/mindmount/crates/mindmount-proto/Cargo.toml` (via `cargo new`)
- Create: `apps/mindmount/crates/mindmount-proto/src/lib.rs`, `src/path.rs`

**Interfaces:**
- Produces: `mindmount_proto::path::{FsPath, PathError, MAX_PATH_BYTES, MAX_SEGMENT_BYTES}`.

  `FsPath` methods:
  - `root() -> FsPath`, `parse(&str) -> Result<FsPath, PathError>`, `from_url_tail(&str) -> Result<FsPath, PathError>`, `to_url_tail(&self) -> String`
  - `as_str(&self) -> &str`, `is_root(&self) -> bool`, `name(&self) -> &str`
  - `parent(&self) -> Option<FsPath>`, `ancestors(&self) -> Vec<FsPath>` (root first, excluding self), `ancestors_and_self(&self) -> Vec<FsPath>`
  - `join(&self, segment: &str) -> Result<FsPath, PathError>`
  - `child_prefix(&self) -> String` (`"/"` for root, otherwise `path + "/"`)
  - `descendant_bounds(&self) -> (String, String)`: descendants satisfy `path > lo AND path < hi`
  - `is_same_or_descendant_of(&self, other: &FsPath) -> bool`
  - `rebase(&self, from: &FsPath, to: &FsPath) -> FsPath`

- [ ] **Step 1: Create the workspace**

```bash
mkdir -p apps/mindmount/crates && cd apps/mindmount
cat > Cargo.toml <<'EOF'
[workspace]
resolver = "3"
members = ["crates/*"]

[workspace.package]
edition = "2024"
license = "MIT"
publish = false
EOF
cat > rust-toolchain.toml <<'EOF'
[toolchain]
channel = "stable"
components = ["rustfmt", "clippy"]
EOF
printf 'target/\n' > .gitignore
cargo new --lib crates/mindmount-proto
cd crates/mindmount-proto
cargo add serde --features derive
cargo add thiserror percent-encoding
cd ../..
```

In `crates/mindmount-proto/Cargo.toml`, replace `edition = "..."` with `edition.workspace = true` and add `license.workspace = true` and `publish.workspace = true`.

- [ ] **Step 2: Write the failing tests**

Replace `crates/mindmount-proto/src/lib.rs` with:

```rust
pub mod path;
```

Create `crates/mindmount-proto/src/path.rs` containing only the tests module for now:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    #[test]
    fn parses_valid_paths() {
        assert_eq!(p("/").as_str(), "/");
        assert_eq!(p("/a/b.md").as_str(), "/a/b.md");
        assert_eq!(p("/ünï cödé/x").as_str(), "/ünï cödé/x");
    }

    #[test]
    fn rejects_invalid_paths() {
        assert_eq!(FsPath::parse("a/b"), Err(PathError::NotAbsolute));
        assert_eq!(FsPath::parse("/a//b"), Err(PathError::EmptySegment));
        assert_eq!(FsPath::parse("/a/./b"), Err(PathError::DotSegment));
        assert_eq!(FsPath::parse("/a/../b"), Err(PathError::DotSegment));
        assert_eq!(FsPath::parse("/a/"), Err(PathError::TrailingSlash));
        assert_eq!(FsPath::parse("/a\0b"), Err(PathError::Nul));
        assert_eq!(FsPath::parse(&format!("/{}", "x".repeat(256))), Err(PathError::SegmentTooLong));
        let long = format!("/{}", vec!["y".repeat(200); 25].join("/"));
        assert_eq!(FsPath::parse(&long), Err(PathError::TooLong));
    }

    #[test]
    fn decodes_url_tail_exactly_once() {
        assert_eq!(FsPath::from_url_tail("reports/q3%20final.md").unwrap().as_str(), "/reports/q3 final.md");
        assert_eq!(FsPath::from_url_tail("a/100%2525").unwrap().as_str(), "/a/100%25");
        assert_eq!(FsPath::from_url_tail("").unwrap(), FsPath::root());
        assert_eq!(FsPath::from_url_tail("a%2Fb"), Err(PathError::BadEncoding));
        assert_eq!(FsPath::from_url_tail("a/%FF"), Err(PathError::BadEncoding));
    }

    #[test]
    fn encodes_url_tail_round_trip() {
        let path = p("/a b/c#d?e%f/ü.md");
        assert_eq!(FsPath::from_url_tail(&path.to_url_tail()).unwrap(), path);
        assert_eq!(FsPath::root().to_url_tail(), "");
    }

    #[test]
    fn navigates_ancestors() {
        let path = p("/a/b/c.md");
        assert_eq!(path.name(), "c.md");
        assert_eq!(path.parent(), Some(p("/a/b")));
        assert_eq!(FsPath::root().parent(), None);
        assert_eq!(path.ancestors(), vec![p("/"), p("/a"), p("/a/b")]);
        assert_eq!(path.ancestors_and_self().last(), Some(&path));
        assert_eq!(p("/a").join("b").unwrap(), p("/a/b"));
        assert_eq!(FsPath::root().join("a").unwrap(), p("/a"));
        assert!(FsPath::root().join("a/b").is_err());
    }

    #[test]
    fn computes_descendant_bounds() {
        assert_eq!(p("/a").descendant_bounds(), ("/a/".to_string(), "/a0".to_string()));
        assert_eq!(FsPath::root().descendant_bounds(), ("/".to_string(), "0".to_string()));
        assert_eq!(p("/a").child_prefix(), "/a/");
        assert_eq!(FsPath::root().child_prefix(), "/");
    }

    #[test]
    fn rebases_and_compares_subtrees() {
        assert!(p("/a/b").is_same_or_descendant_of(&p("/a")));
        assert!(p("/a").is_same_or_descendant_of(&p("/a")));
        assert!(!p("/ab").is_same_or_descendant_of(&p("/a")));
        assert!(p("/x").is_same_or_descendant_of(&FsPath::root()));
        assert_eq!(p("/a/b/c").rebase(&p("/a"), &p("/z")), p("/z/b/c"));
        assert_eq!(p("/a").rebase(&p("/a"), &p("/z/y")), p("/z/y"));
    }
}
```

- [ ] **Step 3: Run the tests to verify they fail**

Run: `cargo test -p mindmount-proto`
Expected: compile errors (`cannot find type FsPath`).

- [ ] **Step 4: Implement `FsPath`**

Put this above the tests module in `path.rs`:

```rust
use std::fmt;

use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use serde::{Deserialize, Serialize};

pub const MAX_PATH_BYTES: usize = 4096;
pub const MAX_SEGMENT_BYTES: usize = 255;

/// Characters escaped inside one URL path segment.
const SEGMENT_ESCAPES: &AsciiSet = &CONTROLS
    .add(b' ').add(b'"').add(b'#').add(b'%').add(b'/').add(b'<').add(b'>')
    .add(b'?').add(b'`').add(b'{').add(b'}').add(b'[').add(b']').add(b'\\')
    .add(b'^').add(b'|');

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct FsPath(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    #[error("path must start with '/'")]
    NotAbsolute,
    #[error("path is longer than {MAX_PATH_BYTES} bytes")]
    TooLong,
    #[error("a path segment is longer than {MAX_SEGMENT_BYTES} bytes")]
    SegmentTooLong,
    #[error("path contains an empty segment")]
    EmptySegment,
    #[error("path contains a '.' or '..' segment")]
    DotSegment,
    #[error("path contains a NUL byte")]
    Nul,
    #[error("path must not end with '/'")]
    TrailingSlash,
    #[error("path is not valid percent-encoded UTF-8")]
    BadEncoding,
}

impl FsPath {
    pub fn root() -> Self {
        Self("/".to_owned())
    }

    pub fn parse(raw: &str) -> Result<Self, PathError> {
        if !raw.starts_with('/') {
            return Err(PathError::NotAbsolute);
        }
        if raw.len() > MAX_PATH_BYTES {
            return Err(PathError::TooLong);
        }
        if raw.contains('\0') {
            return Err(PathError::Nul);
        }
        if raw == "/" {
            return Ok(Self::root());
        }
        if raw.ends_with('/') {
            return Err(PathError::TrailingSlash);
        }
        for segment in raw[1..].split('/') {
            validate_segment(segment)?;
        }
        Ok(Self(raw.to_owned()))
    }

    /// Decodes the URL tail after `/v1/files/` (no leading slash), once per segment, so an
    /// encoded `%2F` can never create a segment boundary.
    pub fn from_url_tail(tail: &str) -> Result<Self, PathError> {
        if tail.is_empty() {
            return Ok(Self::root());
        }
        let mut decoded = Vec::new();
        for raw_segment in tail.split('/') {
            let segment = percent_decode_str(raw_segment)
                .decode_utf8()
                .map_err(|_| PathError::BadEncoding)?;
            if segment.contains('/') {
                return Err(PathError::BadEncoding);
            }
            decoded.push(segment.into_owned());
        }
        Self::parse(&format!("/{}", decoded.join("/")))
    }

    pub fn to_url_tail(&self) -> String {
        self.segments()
            .map(|segment| utf8_percent_encode(segment, SEGMENT_ESCAPES).to_string())
            .collect::<Vec<_>>()
            .join("/")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_root(&self) -> bool {
        self.0 == "/"
    }

    pub fn name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or("")
    }

    pub fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('/').filter(|segment| !segment.is_empty())
    }

    pub fn parent(&self) -> Option<Self> {
        if self.is_root() {
            return None;
        }
        let cut = self.0.rfind('/').unwrap_or(0);
        Some(if cut == 0 { Self::root() } else { Self(self.0[..cut].to_owned()) })
    }

    pub fn ancestors(&self) -> Vec<Self> {
        let mut chain = Vec::new();
        let mut current = self.parent();
        while let Some(path) = current {
            current = path.parent();
            chain.push(path);
        }
        chain.reverse();
        chain
    }

    pub fn ancestors_and_self(&self) -> Vec<Self> {
        let mut chain = self.ancestors();
        chain.push(self.clone());
        chain
    }

    pub fn join(&self, segment: &str) -> Result<Self, PathError> {
        if segment.contains('/') {
            return Err(PathError::EmptySegment);
        }
        Self::parse(&format!("{}{}", self.child_prefix(), segment))
    }

    pub fn child_prefix(&self) -> String {
        if self.is_root() { "/".to_owned() } else { format!("{}/", self.0) }
    }

    /// Descendants are exactly the paths with `lo < path < hi` in byte order.
    /// `'0'` is the byte after `'/'`, so `p + "0"` is above every `p + "/…"`.
    pub fn descendant_bounds(&self) -> (String, String) {
        if self.is_root() {
            return ("/".to_owned(), "0".to_owned());
        }
        (format!("{}/", self.0), format!("{}0", self.0))
    }

    pub fn is_same_or_descendant_of(&self, other: &FsPath) -> bool {
        other.is_root() || self.0 == other.0 || self.0.starts_with(&other.child_prefix())
    }

    /// Replaces the `from` prefix with `to`. The caller guarantees `self` is within `from`.
    pub fn rebase(&self, from: &FsPath, to: &FsPath) -> FsPath {
        let rest = if from.is_root() { &self.0[..] } else { &self.0[from.0.len()..] };
        if rest.is_empty() {
            return to.clone();
        }
        let base = if to.is_root() { "" } else { to.as_str() };
        FsPath(format!("{base}{rest}"))
    }
}

fn validate_segment(segment: &str) -> Result<(), PathError> {
    if segment.is_empty() {
        return Err(PathError::EmptySegment);
    }
    if segment == "." || segment == ".." {
        return Err(PathError::DotSegment);
    }
    if segment.len() > MAX_SEGMENT_BYTES {
        return Err(PathError::SegmentTooLong);
    }
    Ok(())
}

impl fmt::Display for FsPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for FsPath {
    type Error = PathError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<FsPath> for String {
    fn from(value: FsPath) -> Self {
        value.0
    }
}
```

Note on `rebase` when `from` is root: `rest` keeps its leading `/`, so `/x` rebased from `/` onto `/z` becomes `/z/x`. Moving the root itself is rejected by the move endpoint (Plan 2).

- [ ] **Step 5: Run the tests to verify they pass**

Run: `cargo test -p mindmount-proto`
Expected: 7 tests pass.

- [ ] **Step 6: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): workspace and FsPath

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 2: Wire types and error codes

**Files:**
- Create: `crates/mindmount-proto/src/error.rs`, `crates/mindmount-proto/src/types.rs`
- Modify: `crates/mindmount-proto/src/lib.rs`

**Interfaces:**
- Produces:
  - `mindmount_proto::error::{ErrorCode, ApiError}`
  - `mindmount_proto::types::{NodeKind, EntryMeta, ListResponse, etag(node_id: Uuid, version: i64) -> String, parse_etag(&str) -> Option<(Uuid, i64)>}`
- `ErrorCode` variants (serialized snake_case): `InvalidPath`, `InvalidRequest`, `Unauthenticated`, `Forbidden`, `NotFound`, `AlreadyExists`, `NotADirectory`, `IsADirectory`, `LinkLoop`, `ExternalKeyConflict`, `VersionConflict`, `TooLarge`, `Unavailable`, `Internal`.

- [ ] **Step 1: Add dependencies**

```bash
cd crates/mindmount-proto
cargo add uuid --features serde,v4
cargo add chrono --features serde
cargo add serde_json
cd ../..
```

- [ ] **Step 2: Write the failing tests**

`crates/mindmount-proto/src/lib.rs`:

```rust
pub mod error;
pub mod path;
pub mod types;
```

`crates/mindmount-proto/src/types.rs` (tests first):

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn etag_round_trips() {
        let id = Uuid::new_v4();
        let tag = etag(id, 7);
        assert_eq!(tag, format!("\"{id}:7\""));
        assert_eq!(parse_etag(&tag), Some((id, 7)));
        assert_eq!(parse_etag("W/\"x\""), None);
        assert_eq!(parse_etag("\"not-a-uuid:1\""), None);
    }

    #[test]
    fn node_kind_serializes_snake_case() {
        assert_eq!(serde_json::to_string(&NodeKind::File).unwrap(), "\"file\"");
        assert_eq!(serde_json::to_string(&NodeKind::Dir).unwrap(), "\"dir\"");
    }
}
```

`crates/mindmount-proto/src/error.rs` (tests first):

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_wire_format() {
        let error = ApiError {
            code: ErrorCode::NotADirectory,
            message: "x".into(),
            path: Some("/a".into()),
            request_id: "r1".into(),
            item_index: None,
            redacted: None,
        };
        let json = serde_json::to_value(&error).unwrap();
        assert_eq!(json["code"], "not_a_directory");
        assert!(json.get("item_index").is_none());
    }
}
```

- [ ] **Step 3: Run the tests to verify they fail**

Run: `cargo test -p mindmount-proto`
Expected: compile errors for the missing types.

- [ ] **Step 4: Implement the types**

Above the tests in `error.rs`:

```rust
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidPath,
    InvalidRequest,
    Unauthenticated,
    Forbidden,
    NotFound,
    AlreadyExists,
    NotADirectory,
    IsADirectory,
    LinkLoop,
    ExternalKeyConflict,
    VersionConflict,
    TooLarge,
    Unavailable,
    Internal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redacted: Option<bool>,
}
```

Above the tests in `types.rs`:

```rust
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::path::FsPath;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    File,
    Link,
    /// An anchor row, or an implicit folder in listings (`implicit = true`).
    Dir,
}

/// Metadata for one entry: returned by `stat`, `list`, and every write.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EntryMeta {
    pub path: FsPath,
    pub name: String,
    pub kind: NodeKind,
    /// True for a folder that exists only because paths exist under it.
    pub implicit: bool,
    pub node_id: Option<Uuid>,
    pub size_bytes: Option<i64>,
    pub media_type: Option<String>,
    pub version: Option<i64>,
    pub etag: Option<String>,
    /// Lowercase hex.
    pub content_sha256: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub created_by: Option<String>,
    pub modified_at: Option<DateTime<Utc>>,
    pub modified_by: Option<String>,
    pub can_write: bool,
    pub acl_id: Option<Uuid>,
    pub link_target: Option<FsPath>,
    pub traverse: Option<bool>,
    pub metadata: Option<serde_json::Value>,
}

impl EntryMeta {
    pub fn implicit_dir(path: FsPath, can_write: bool) -> Self {
        Self {
            name: path.name().to_owned(),
            path,
            kind: NodeKind::Dir,
            implicit: true,
            node_id: None,
            size_bytes: None,
            media_type: None,
            version: None,
            etag: None,
            content_sha256: None,
            created_at: None,
            created_by: None,
            modified_at: None,
            modified_by: None,
            can_write,
            acl_id: None,
            link_target: None,
            traverse: None,
            metadata: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListResponse {
    pub entries: Vec<EntryMeta>,
    pub next_cursor: Option<String>,
}

pub fn etag(node_id: Uuid, version: i64) -> String {
    format!("\"{node_id}:{version}\"")
}

pub fn parse_etag(raw: &str) -> Option<(Uuid, i64)> {
    let inner = raw.trim().strip_prefix('"')?.strip_suffix('"')?;
    let (id, version) = inner.split_once(':')?;
    Some((Uuid::parse_str(id).ok()?, version.parse().ok()?))
}
```

- [ ] **Step 5: Run the tests to verify they pass**

Run: `cargo test -p mindmount-proto`
Expected: all tests pass (10).

- [ ] **Step 6: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): wire types and error codes

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 3: Server crate and configuration

**Files:**
- Create: `crates/mindmount-server/Cargo.toml` (via `cargo new`), `src/lib.rs`, `src/config.rs`
- Create: `apps/mindmount/mindmount.example.toml`

**Interfaces:**
- Produces:
  - `mindmount_server::config::{Config, AuthConfig, AuthMode, IssuerConfig, BlobConfig, BlobBackend, Limits}`
  - `Config::load(file: Option<&std::path::Path>) -> Result<Config, figment::Error>`
- `Config` fields: `listen_addr: SocketAddr`, `database_url: String`, `auth: AuthConfig`, `blobs: BlobConfig`, `limits: Limits`.
- `AuthConfig` fields: `mode: AuthMode { Jwt, None }`, `issuers: Vec<IssuerConfig>`, `allow_hs256: bool`.
- `IssuerConfig` fields: `issuer`, `audience`, `jwks_url: Option<String>`, `public_key_file: Option<PathBuf>`, `hs256_secret_env: Option<String>`.
- `BlobConfig` fields: `backend: BlobBackend::S3`, `bucket`, `region`, `endpoint: Option<String>`, `force_path_style: bool`, `prefix: String` (default `"mindmount"`).
- `Limits` fields (defaults from the spec):

  | Field | Default |
  |---|---|
  | `max_file_bytes: u64` | 5 GiB |
  | `inline_text_max_bytes: usize` | 262,144 |
  | `edit_blob_max_bytes: u64` | 5 MB |
  | `write_batch_max_items: usize` | 1,000 |
  | `write_batch_max_bytes: usize` | 50 MB |
  | `read_batch_max_bytes: usize` | 32 MB |
  | `list_max: usize` | 1,000 |
  | `large_upload_concurrency: usize` | 32 |
  | `upload_part_bytes: usize` | 8 MiB |
  | `upload_parts_in_flight: usize` | 2 |
  | `max_link_hops: u8` | 8 |
  | `metadata_header_max_bytes: usize` | 4,096 |
  | `context_header_max_bytes: usize` | 1,024 |
  | `presign_ttl_secs: u64` | 300 |

- [ ] **Step 1: Create the crate**

```bash
cargo new --lib crates/mindmount-server
cd crates/mindmount-server
cargo add mindmount-proto --path ../mindmount-proto
cargo add serde --features derive
cargo add figment --features toml,env
cargo add --dev figment --features toml,env,test
cd ../..
```

Use the workspace `edition`, `license` and `publish` keys, as in Task 1.

- [ ] **Step 2: Write the failing tests**

`src/lib.rs`:

```rust
pub mod config;
```

`src/config.rs` (tests first):

```rust
#[cfg(test)]
mod tests {
    use std::path::Path;

    use figment::Jail;

    use super::*;

    const MINIMAL: &str = r#"
        database_url = "postgres://localhost/mindmount"
        [blobs]
        backend = "s3"
        bucket = "mindmount"
    "#;

    #[test]
    fn loads_file_with_defaults() {
        Jail::expect_with(|jail| {
            jail.create_file("mindmount.toml", MINIMAL)?;
            let config = Config::load(Some(Path::new("mindmount.toml")))?;
            assert_eq!(config.auth.mode, AuthMode::Jwt);
            assert_eq!(config.limits.inline_text_max_bytes, 262_144);
            assert_eq!(config.limits.max_file_bytes, 5 * 1024 * 1024 * 1024);
            assert_eq!(config.blobs.prefix, "mindmount");
            assert_eq!(config.listen_addr.port(), 7070);
            Ok(())
        });
    }

    #[test]
    fn env_overrides_file() {
        Jail::expect_with(|jail| {
            jail.create_file("mindmount.toml", MINIMAL)?;
            jail.set_env("MINDMOUNT_AUTH_MODE", "none");
            jail.set_env("MINDMOUNT_BLOBS__BUCKET", "other");
            jail.set_env("MINDMOUNT_LIMITS__LIST_MAX", "50");
            let config = Config::load(Some(Path::new("mindmount.toml")))?;
            assert_eq!(config.auth.mode, AuthMode::None);
            assert_eq!(config.blobs.bucket, "other");
            assert_eq!(config.limits.list_max, 50);
            Ok(())
        });
    }

    #[test]
    fn loads_from_env_only() {
        Jail::expect_with(|jail| {
            jail.set_env("MINDMOUNT_DATABASE_URL", "postgres://x/y");
            jail.set_env("MINDMOUNT_BLOBS__BACKEND", "s3");
            jail.set_env("MINDMOUNT_BLOBS__BUCKET", "b");
            let config = Config::load(None)?;
            assert_eq!(config.database_url, "postgres://x/y");
            Ok(())
        });
    }
}
```

- [ ] **Step 3: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server config`
Expected: compile errors (`Config` not found).

- [ ] **Step 4: Implement the configuration**

Above the tests in `src/config.rs`:

```rust
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use figment::Figment;
use figment::providers::{Env, Format, Toml};
use serde::Deserialize;

const ENV_PREFIX: &str = "MINDMOUNT_";
const AUTH_MODE_ENV: &str = "MINDMOUNT_AUTH_MODE";

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default = "default_listen_addr")]
    pub listen_addr: SocketAddr,
    pub database_url: String,
    #[serde(default)]
    pub auth: AuthConfig,
    pub blobs: BlobConfig,
    #[serde(default)]
    pub limits: Limits,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthMode {
    #[default]
    Jwt,
    None,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AuthConfig {
    #[serde(default)]
    pub mode: AuthMode,
    #[serde(default)]
    pub issuers: Vec<IssuerConfig>,
    #[serde(default)]
    pub allow_hs256: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct IssuerConfig {
    pub issuer: String,
    pub audience: String,
    pub jwks_url: Option<String>,
    pub public_key_file: Option<PathBuf>,
    /// Name of the env var holding an HS256 secret. Used only when `allow_hs256` is true.
    pub hs256_secret_env: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BlobBackend {
    S3,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BlobConfig {
    pub backend: BlobBackend,
    pub bucket: String,
    #[serde(default = "default_region")]
    pub region: String,
    pub endpoint: Option<String>,
    #[serde(default)]
    pub force_path_style: bool,
    #[serde(default = "default_prefix")]
    pub prefix: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Limits {
    pub max_file_bytes: u64,
    pub inline_text_max_bytes: usize,
    pub edit_blob_max_bytes: u64,
    pub write_batch_max_items: usize,
    pub write_batch_max_bytes: usize,
    pub read_batch_max_bytes: usize,
    pub list_max: usize,
    pub large_upload_concurrency: usize,
    pub upload_part_bytes: usize,
    pub upload_parts_in_flight: usize,
    pub max_link_hops: u8,
    pub metadata_header_max_bytes: usize,
    pub context_header_max_bytes: usize,
    pub presign_ttl_secs: u64,
}

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_file_bytes: 5 * 1024 * MIB as u64,
            inline_text_max_bytes: 256 * KIB,
            edit_blob_max_bytes: 5_000_000,
            write_batch_max_items: 1_000,
            write_batch_max_bytes: 50_000_000,
            read_batch_max_bytes: 32 * MIB,
            list_max: 1_000,
            large_upload_concurrency: 32,
            upload_part_bytes: 8 * MIB,
            upload_parts_in_flight: 2,
            max_link_hops: 8,
            metadata_header_max_bytes: 4 * KIB,
            context_header_max_bytes: KIB,
            presign_ttl_secs: 300,
        }
    }
}

fn default_listen_addr() -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], 7070))
}

fn default_region() -> String {
    "us-east-1".to_owned()
}

fn default_prefix() -> String {
    "mindmount".to_owned()
}

impl Config {
    /// File first, then `MINDMOUNT_*` env vars (`__` separates nested keys).
    /// `MINDMOUNT_AUTH_MODE` is the documented single-underscore alias for `auth.mode`.
    pub fn load(file: Option<&Path>) -> Result<Self, figment::Error> {
        let mut figment = Figment::new();
        if let Some(file) = file {
            figment = figment.merge(Toml::file(file));
        }
        figment
            .merge(Env::prefixed(ENV_PREFIX).split("__").ignore(&["auth_mode"]))
            .merge(Env::raw().only(&[AUTH_MODE_ENV]).map(|_| "auth.mode".into()))
            .extract()
    }
}
```

- [ ] **Step 5: Add the example config**

`apps/mindmount/mindmount.example.toml`:

```toml
listen_addr = "0.0.0.0:7070"
database_url = "postgres://mindmount_server:change-me@localhost:5432/mindmount"

[auth]
mode = "jwt"            # or "none" (open mode; also MINDMOUNT_AUTH_MODE=none)

[[auth.issuers]]
issuer = "https://app.example.com"
audience = "mindmount"
public_key_file = "./dev-keys/issuer.pub"
# jwks_url = "https://app.example.com/.well-known/jwks.json"

[blobs]
backend = "s3"
bucket = "mindmount"
region = "us-east-1"
endpoint = "http://localhost:9090"
force_path_style = true
# Credentials come from the standard AWS chain (AWS_ACCESS_KEY_ID, IAM role, ...), never this file.
```

- [ ] **Step 6: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server config`
Expected: 3 tests pass.

- [ ] **Step 7: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): server crate and configuration

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 4: Database schema, `Db`, and the test environment

**Files:**
- Create: `apps/mindmount/migrations/0001_init.sql`
- Create: `crates/mindmount-server/src/db.rs`, `src/error.rs`
- Modify: `crates/mindmount-server/src/lib.rs`
- Create: `crates/mindmount-server/tests/common/mod.rs`, `tests/schema.rs`
- Create: `apps/mindmount/docker-compose.yml`

**Interfaces:**
- Produces:
  - `mindmount_server::db::{Db, MIGRATOR}`
    - `Db::connect(url: &str, max_connections: u32) -> Result<Db, sqlx::Error>`
    - `Db::pool(&self) -> &PgPool`
    - `Db::tenant_tx(&self, tenant: Uuid) -> Result<Transaction<'static, Postgres>, AppError>`
    - `Db::tenant_read_tx(&self, tenant: Uuid) -> Result<Transaction<'static, Postgres>, AppError>`: `REPEATABLE READ, READ ONLY`. Every read endpoint uses it, so metadata and content come from one snapshot.
  - `mindmount_server::error::{AppError, AppResult<T>}`
    - `AppError` fields: `code`, `message`, `path`, `item_index`, `redacted`, `retry_after_secs`, `obstruction_carrier: Option<Uuid>` (never serialized)
    - `obstructed_by(carrier: Uuid) -> Self`. `IntoResponse` puts an `error::Obstruction { carrier, path, item_index }` response extension on errors that have one. `Obstruction::concealed() -> AppError` gives the `not_found` replacement and keeps `item_index`.
    - Constructors: `not_found(path)`, `forbidden(msg)`, `invalid_path(PathError)`, `invalid_request(msg)`, `unauthenticated(msg)`, `version_conflict(msg)`, `already_exists(path)`, `not_a_directory(path)`, `is_a_directory(path)`, `link_loop(path)`, `external_key_conflict(key)`, `too_large(msg)`, `unavailable(msg)`, `internal(msg)`
    - `with_item_index(i)`; `IntoResponse`; `From<sqlx::Error>`
  - `REQUEST_ID` task-local: `tokio::task_local! { pub static REQUEST_ID: String; }`
  - Test support: `common::env() -> &'static TestEnv`, with fields `admin_db_url`, `app_db_url`, `s3_endpoint`, `bucket`.
  - Test support: `common::app_pool() -> PgPool` (connects as the app role).

- [ ] **Step 1: Add dependencies**

```bash
cd crates/mindmount-server
cargo add sqlx --features runtime-tokio,tls-rustls-ring-webpki,postgres,uuid,chrono,json,migrate,macros
cargo add tokio --features full
cargo add uuid --features serde,v4
cargo add chrono --features serde
cargo add serde_json thiserror tracing
cargo add axum
cargo add --dev testcontainers testcontainers-modules --features testcontainers-modules/postgres
cargo add --dev reqwest --features json,stream
cd ../..
```

If `cargo add` rejects the sqlx TLS feature name, run `cargo info sqlx` and pick its rustls feature. Only the TLS feature name changes between sqlx releases.

- [ ] **Step 2: Write the migration**

`apps/mindmount/migrations/0001_init.sql`:

```sql
-- mindmount schema. The server connects as a login role that is a member of mindmount_app
-- and does not own these tables, so row-level security applies to it.

DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'mindmount_app') THEN
        CREATE ROLE mindmount_app NOLOGIN;
    END IF;
END $$;

CREATE FUNCTION mindmount_current_tenant() RETURNS uuid
LANGUAGE sql STABLE
AS $$ SELECT nullif(current_setting('mindmount.tenant', true), '')::uuid $$;

CREATE TABLE tenants (
    id           UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    external_id  TEXT NOT NULL UNIQUE,
    settings     JSONB NOT NULL DEFAULT '{}',
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE blobs (
    tenant_id     UUID NOT NULL,
    sha256        BYTEA NOT NULL,
    object_key    TEXT NOT NULL,
    size_bytes    BIGINT NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_used_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, sha256)
) PARTITION BY HASH (tenant_id);

CREATE TABLE nodes (
    tenant_id      UUID NOT NULL,
    id             UUID NOT NULL DEFAULT gen_random_uuid(),
    path           TEXT COLLATE "C" NOT NULL,
    name           TEXT COLLATE "C" GENERATED ALWAYS AS (substring(path FROM '[^/]*$')) STORED,
    kind           TEXT NOT NULL CHECK (kind IN ('file', 'link', 'dir')),
    target_id      UUID,
    traverse       BOOLEAN,
    acl_node_id    UUID NOT NULL,
    external_key   TEXT,
    content        TEXT,
    blob_sha256    BYTEA,
    content_sha256 BYTEA,
    size_bytes     BIGINT,
    media_type     TEXT,
    version        BIGINT NOT NULL DEFAULT 1,
    snapshots      BOOLEAN,
    metadata       JSONB NOT NULL DEFAULT '{}',
    created_by     TEXT NOT NULL,
    modified_by    TEXT NOT NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    modified_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, id),
    FOREIGN KEY (tenant_id, target_id)   REFERENCES nodes (tenant_id, id) ON DELETE CASCADE,
    FOREIGN KEY (tenant_id, acl_node_id) REFERENCES nodes (tenant_id, id),
    FOREIGN KEY (tenant_id, blob_sha256) REFERENCES blobs (tenant_id, sha256),
    CHECK (kind <> 'file' OR (target_id IS NULL AND traverse IS NULL AND snapshots IS NULL
           AND content_sha256 IS NOT NULL AND size_bytes IS NOT NULL
           AND ((content IS NULL) <> (blob_sha256 IS NULL)))),
    CHECK (kind <> 'link' OR (target_id IS NOT NULL AND traverse IS NOT NULL AND snapshots IS NULL
           AND content IS NULL AND blob_sha256 IS NULL)),
    CHECK (kind <> 'dir' OR (target_id IS NULL AND traverse IS NULL
           AND content IS NULL AND blob_sha256 IS NULL))
) PARTITION BY HASH (tenant_id);

CREATE UNIQUE INDEX nodes_path ON nodes (tenant_id, path)
    INCLUDE (acl_node_id, kind, size_bytes, modified_at, version);
CREATE INDEX nodes_links ON nodes (tenant_id, path) WHERE kind = 'link';
CREATE INDEX nodes_name ON nodes (tenant_id, name, path);
CREATE INDEX nodes_target ON nodes (tenant_id, target_id) WHERE target_id IS NOT NULL;
CREATE UNIQUE INDEX nodes_external_key ON nodes (tenant_id, external_key) WHERE external_key IS NOT NULL;

CREATE TABLE acl_entries (
    tenant_id       UUID NOT NULL,
    acl_node_id     UUID NOT NULL,
    principal_type  TEXT NOT NULL CHECK (principal_type IN ('user', 'group', 'tenant')),
    principal_id    TEXT NOT NULL,
    can_read        BOOLEAN NOT NULL,
    can_write       BOOLEAN NOT NULL CHECK (can_read OR NOT can_write),
    granted_by      TEXT NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, acl_node_id, principal_type, principal_id),
    FOREIGN KEY (tenant_id, acl_node_id) REFERENCES nodes (tenant_id, id) ON DELETE CASCADE
) PARTITION BY HASH (tenant_id);

CREATE INDEX acl_entries_principal ON acl_entries (tenant_id, principal_type, principal_id, acl_node_id);

-- A sequence instead of an identity column: identity columns on partitioned tables need Postgres 17.
CREATE SEQUENCE changes_id_seq AS BIGINT;

CREATE TABLE changes (
    tenant_id        UUID NOT NULL,
    id               BIGINT NOT NULL DEFAULT nextval('changes_id_seq'),
    operation_id     UUID NOT NULL,
    node_id          UUID NOT NULL,
    op               TEXT NOT NULL CHECK (op IN ('create','write','edit','move','delete',
                                                 'link','unlink','acl','policy','restore',
                                                 'metadata')),
    path             TEXT COLLATE "C" NOT NULL,
    old_path         TEXT COLLATE "C",
    acl_node_id      UUID NOT NULL,
    old_acl_node_id  UUID,
    content_sha256   BYTEA,
    size_bytes       BIGINT,
    actor            TEXT NOT NULL,
    context          JSONB,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, id)
) PARTITION BY HASH (tenant_id);

CREATE INDEX changes_path ON changes (tenant_id, path, id DESC);
CREATE INDEX changes_old_path ON changes (tenant_id, old_path, id DESC) WHERE old_path IS NOT NULL;
CREATE INDEX changes_node ON changes (tenant_id, node_id, id DESC);

CREATE TABLE snapshots (
    tenant_id      UUID NOT NULL,
    change_id      BIGINT NOT NULL,
    node_id        UUID NOT NULL,
    acl_node_id    UUID NOT NULL,
    content        TEXT,
    blob_sha256    BYTEA,
    content_sha256 BYTEA NOT NULL,
    size_bytes     BIGINT NOT NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, change_id),
    FOREIGN KEY (tenant_id, blob_sha256) REFERENCES blobs (tenant_id, sha256),
    CHECK ((content IS NULL) <> (blob_sha256 IS NULL))
) PARTITION BY HASH (tenant_id);

CREATE INDEX snapshots_node ON snapshots (tenant_id, node_id, change_id DESC);

DO $$
DECLARE
    tenant_table TEXT;
    remainder INT;
BEGIN
    FOREACH tenant_table IN ARRAY ARRAY['blobs', 'nodes', 'acl_entries', 'changes', 'snapshots'] LOOP
        FOR remainder IN 0..31 LOOP
            EXECUTE format(
                'CREATE TABLE %I PARTITION OF %I FOR VALUES WITH (MODULUS 32, REMAINDER %s)',
                tenant_table || '_p' || remainder, tenant_table, remainder);
        END LOOP;
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tenant_table);
        EXECUTE format(
            'CREATE POLICY tenant_isolation ON %I
                 USING (tenant_id = mindmount_current_tenant())
                 WITH CHECK (tenant_id = mindmount_current_tenant())',
            tenant_table);
        EXECUTE format('GRANT SELECT, INSERT, UPDATE, DELETE ON %I TO mindmount_app', tenant_table);
    END LOOP;
END $$;

GRANT SELECT, INSERT ON tenants TO mindmount_app;
GRANT USAGE ON SEQUENCE changes_id_seq TO mindmount_app;
GRANT EXECUTE ON FUNCTION mindmount_current_tenant() TO mindmount_app;
```

- [ ] **Step 3: Write `error.rs` and `db.rs`**

`src/error.rs`:

```rust
use mindmount_proto::error::{ApiError, ErrorCode};
use mindmount_proto::path::PathError;
use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use uuid::Uuid;

tokio::task_local! {
    /// Set per request by the request-id middleware; read when rendering errors.
    pub static REQUEST_ID: String;
}

pub type AppResult<T> = Result<T, AppError>;

#[derive(Debug, Clone, thiserror::Error)]
#[error("{code:?}: {message}")]
pub struct AppError {
    pub code: ErrorCode,
    pub message: String,
    pub path: Option<String>,
    pub item_index: Option<usize>,
    pub redacted: Option<bool>,
    pub retry_after_secs: Option<u64>,
    /// Carrier of the node that caused a structural error (a file where a folder was
    /// expected). Never serialized: the concealment middleware turns the error into
    /// `not_found` when the caller cannot read that carrier.
    pub obstruction_carrier: Option<Uuid>,
}

/// Response extension that carries `AppError::obstruction_carrier` to the concealment middleware.
#[derive(Debug, Clone)]
pub struct Obstruction {
    pub carrier: Uuid,
    pub path: Option<String>,
    pub item_index: Option<usize>,
}

impl Obstruction {
    /// The error shown instead when the caller cannot read the obstructing node.
    pub fn concealed(&self) -> AppError {
        let error = AppError::not_found(self.path.clone().unwrap_or_default());
        match self.item_index {
            Some(index) => error.with_item_index(index),
            None => error,
        }
    }
}

impl AppError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            path: None,
            item_index: None,
            redacted: None,
            retry_after_secs: None,
            obstruction_carrier: None,
        }
    }

    pub fn obstructed_by(mut self, carrier: Uuid) -> Self {
        self.obstruction_carrier = Some(carrier);
        self
    }

    fn at(mut self, path: impl ToString) -> Self {
        self.path = Some(path.to_string());
        self
    }

    pub fn with_item_index(mut self, index: usize) -> Self {
        self.item_index = Some(index);
        self
    }

    pub fn not_found(path: impl ToString) -> Self {
        Self::new(ErrorCode::NotFound, "not found").at(path)
    }
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Forbidden, message)
    }
    pub fn invalid_path(error: PathError) -> Self {
        Self::new(ErrorCode::InvalidPath, error.to_string())
    }
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidRequest, message)
    }
    pub fn unauthenticated(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unauthenticated, message)
    }
    pub fn version_conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::VersionConflict, message)
    }
    pub fn already_exists(path: impl ToString) -> Self {
        Self::new(ErrorCode::AlreadyExists, "already exists").at(path)
    }
    pub fn not_a_directory(path: impl ToString) -> Self {
        Self::new(ErrorCode::NotADirectory, "a path component is a file").at(path)
    }
    pub fn is_a_directory(path: impl ToString) -> Self {
        Self::new(ErrorCode::IsADirectory, "path is a folder").at(path)
    }
    pub fn link_loop(path: impl ToString) -> Self {
        Self::new(ErrorCode::LinkLoop, "too many link hops").at(path)
    }
    pub fn external_key_conflict(key: &str) -> Self {
        Self::new(ErrorCode::ExternalKeyConflict, format!("external key {key:?} belongs to a node at another path"))
    }
    pub fn too_large(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::TooLarge, message)
    }
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self { retry_after_secs: Some(1), ..Self::new(ErrorCode::Unavailable, message) }
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }

    pub fn status(&self) -> StatusCode {
        match self.code {
            ErrorCode::InvalidPath | ErrorCode::InvalidRequest => StatusCode::BAD_REQUEST,
            ErrorCode::Unauthenticated => StatusCode::UNAUTHORIZED,
            ErrorCode::Forbidden => StatusCode::FORBIDDEN,
            ErrorCode::NotFound => StatusCode::NOT_FOUND,
            ErrorCode::AlreadyExists
            | ErrorCode::NotADirectory
            | ErrorCode::IsADirectory
            | ErrorCode::LinkLoop
            | ErrorCode::ExternalKeyConflict => StatusCode::CONFLICT,
            ErrorCode::VersionConflict => StatusCode::PRECONDITION_FAILED,
            ErrorCode::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            ErrorCode::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        if self.code == ErrorCode::Internal {
            tracing::error!(message = %self.message, "internal error");
        }
        let request_id = REQUEST_ID.try_with(Clone::clone).unwrap_or_default();
        let status = self.status();
        let retry_after = self.retry_after_secs;
        let obstruction = self.obstruction_carrier.map(|carrier| Obstruction {
            carrier,
            path: self.path.clone(),
            item_index: self.item_index,
        });
        let body = ApiError {
            code: self.code,
            message: if self.code == ErrorCode::Internal { "internal error".into() } else { self.message },
            path: self.path,
            request_id,
            item_index: self.item_index,
            redacted: self.redacted,
        };
        let mut response = (status, Json(body)).into_response();
        if let Some(seconds) = retry_after {
            response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        if let Some(obstruction) = obstruction {
            response.extensions_mut().insert(obstruction);
        }
        response
    }
}

impl From<sqlx::Error> for AppError {
    fn from(error: sqlx::Error) -> Self {
        match &error {
            sqlx::Error::PoolTimedOut | sqlx::Error::Io(_) | sqlx::Error::PoolClosed => {
                Self::unavailable("database unavailable")
            }
            _ => Self::internal(error.to_string()),
        }
    }
}
```

`src/db.rs`:

```rust
use sqlx::migrate::Migrator;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::error::AppResult;

pub static MIGRATOR: Migrator = sqlx::migrate!("../../migrations");

#[derive(Clone)]
pub struct Db {
    pool: PgPool,
}

impl Db {
    pub async fn connect(url: &str, max_connections: u32) -> Result<Self, sqlx::Error> {
        let pool = PgPoolOptions::new().max_connections(max_connections).connect(url).await?;
        Ok(Self { pool })
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// A transaction scoped to one tenant: row-level security sees only that tenant's rows.
    pub async fn tenant_tx(&self, tenant: Uuid) -> AppResult<Transaction<'static, Postgres>> {
        let mut tx = self.pool.begin().await?;
        scope_to_tenant(&mut tx, tenant).await?;
        Ok(tx)
    }

    /// A read-only tenant transaction on one snapshot. Reads take metadata (version, size,
    /// ETag) and content in separate queries; under READ COMMITTED a concurrent overwrite
    /// between them would pair an old ETag with new bytes.
    pub async fn tenant_read_tx(&self, tenant: Uuid) -> AppResult<Transaction<'static, Postgres>> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        scope_to_tenant(&mut tx, tenant).await?;
        Ok(tx)
    }
}

async fn scope_to_tenant(tx: &mut Transaction<'static, Postgres>, tenant: Uuid) -> AppResult<()> {
    sqlx::query("SELECT set_config('mindmount.tenant', $1, true)")
        .bind(tenant.to_string())
        .execute(&mut **tx)
        .await?;
    Ok(())
}
```

`SET TRANSACTION` must be the first statement in the transaction, so it runs before
`set_config`.

`src/lib.rs`:

```rust
pub mod config;
pub mod db;
pub mod error;
```

- [ ] **Step 4: Write the test environment**

`tests/common/mod.rs`:

```rust
#![allow(dead_code)]

use std::sync::OnceLock;
use std::time::Duration;

use sqlx::PgPool;
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{GenericImage, ImageExt};
use testcontainers_modules::postgres::Postgres;

pub const BUCKET: &str = "mindmount-test";
const APP_ROLE_PASSWORD: &str = "test";

pub struct TestEnv {
    pub admin_db_url: String,
    pub app_db_url: String,
    pub s3_endpoint: String,
    pub bucket: String,
}

static ENV: OnceLock<TestEnv> = OnceLock::new();

/// Containers live on a dedicated thread with its own runtime, so every `#[tokio::test]`
/// runtime can share them safely. They are removed by the testcontainers reaper on exit.
pub fn env() -> &'static TestEnv {
    ENV.get_or_init(|| {
        // SAFETY: called once, before any test spawns S3 clients that read these variables.
        unsafe {
            std::env::set_var("AWS_ACCESS_KEY_ID", "test");
            std::env::set_var("AWS_SECRET_ACCESS_KEY", "test");
            std::env::set_var("AWS_REGION", "us-east-1");
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().expect("runtime");
            runtime.block_on(async move {
                let postgres = Postgres::default().with_tag("16-alpine").start().await.expect("postgres");
                let s3 = GenericImage::new("adobe/s3mock", "4.7.0")
                    .with_exposed_port(9090.tcp())
                    .with_wait_for(WaitFor::Nothing)
                    .with_env_var("initialBuckets", BUCKET)
                    .start()
                    .await
                    .expect("s3mock");
                let pg_port = postgres.get_host_port_ipv4(5432).await.expect("pg port");
                let s3_port = s3.get_host_port_ipv4(9090).await.expect("s3 port");
                let s3_endpoint = format!("http://127.0.0.1:{s3_port}");
                wait_for_http(&s3_endpoint).await;

                let admin_db_url = format!("postgres://postgres:postgres@127.0.0.1:{pg_port}/postgres");
                let admin = PgPool::connect(&admin_db_url).await.expect("admin pool");
                mindmount_server::db::MIGRATOR.run(&admin).await.expect("migrations");
                sqlx::raw_sql(&format!(
                    "CREATE ROLE mindmount_test LOGIN PASSWORD '{APP_ROLE_PASSWORD}' IN ROLE mindmount_app"
                ))
                .execute(&admin)
                .await
                .expect("app role");
                admin.close().await;

                sender
                    .send(TestEnv {
                        app_db_url: format!(
                            "postgres://mindmount_test:{APP_ROLE_PASSWORD}@127.0.0.1:{pg_port}/postgres"
                        ),
                        admin_db_url,
                        s3_endpoint,
                        bucket: BUCKET.to_owned(),
                    })
                    .expect("send env");
                let _keep_alive = (postgres, s3);
                std::future::pending::<()>().await;
            });
        });
        receiver.recv_timeout(Duration::from_secs(180)).expect("test environment did not start")
    })
}

async fn wait_for_http(url: &str) {
    let client = reqwest::Client::new();
    for _ in 0..120 {
        if client.get(url).send().await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("{url} did not become ready");
}

pub async fn app_pool() -> PgPool {
    PgPool::connect(&env().app_db_url).await.expect("app pool")
}
```

- [ ] **Step 5: Write the failing schema tests**

`tests/schema.rs`:

```rust
mod common;

use mindmount_server::db::Db;
use uuid::Uuid;

async fn insert_root(db: &Db, tenant: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    let mut tx = db.tenant_tx(tenant).await.unwrap();
    sqlx::query(
        "INSERT INTO nodes (tenant_id, id, path, kind, acl_node_id, created_by, modified_by)
         VALUES ($1, $2, '/', 'dir', $2, 'test', 'test')",
    )
    .bind(tenant)
    .bind(id)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    id
}

async fn count_nodes(db: &Db, tenant: Uuid) -> i64 {
    let mut tx = db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT count(*) FROM nodes").fetch_one(&mut *tx).await.unwrap()
}

#[tokio::test]
async fn row_level_security_isolates_tenants() {
    let db = Db::connect(&common::env().app_db_url, 4).await.unwrap();
    let tenant_a = Uuid::new_v4();
    let tenant_b = Uuid::new_v4();
    insert_root(&db, tenant_a).await;

    assert_eq!(count_nodes(&db, tenant_a).await, 1);
    assert_eq!(count_nodes(&db, tenant_b).await, 0);
}

#[tokio::test]
async fn rows_for_another_tenant_are_rejected() {
    let db = Db::connect(&common::env().app_db_url, 4).await.unwrap();
    let mut tx = db.tenant_tx(Uuid::new_v4()).await.unwrap();
    let id = Uuid::new_v4();
    let result = sqlx::query(
        "INSERT INTO nodes (tenant_id, id, path, kind, acl_node_id, created_by, modified_by)
         VALUES ($1, $2, '/', 'dir', $2, 'test', 'test')",
    )
    .bind(Uuid::new_v4())
    .bind(id)
    .execute(&mut *tx)
    .await;
    assert!(result.is_err(), "WITH CHECK must reject another tenant's row");
}

#[tokio::test]
async fn nothing_is_visible_without_a_tenant() {
    let pool = common::app_pool().await;
    let visible: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes").fetch_one(&pool).await.unwrap();
    assert_eq!(visible, 0);
}

#[tokio::test]
async fn read_transactions_see_one_snapshot_and_cannot_write() {
    let db = Db::connect(&common::env().app_db_url, 4).await.unwrap();
    let tenant = Uuid::new_v4();
    insert_root(&db, tenant).await;

    let mut read = db.tenant_read_tx(tenant).await.unwrap();
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes").fetch_one(&mut *read).await.unwrap();
    let root: Uuid = sqlx::query_scalar("SELECT id FROM nodes WHERE path = '/'").fetch_one(&mut *read).await.unwrap();

    let mut write = db.tenant_tx(tenant).await.unwrap();
    sqlx::query(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content, content_sha256, size_bytes, created_by, modified_by)
         VALUES ($1, '/late.md', 'file', $2, 'x', '\\x00', 1, 't', 't')",
    )
    .bind(tenant)
    .bind(root)
    .execute(&mut *write)
    .await
    .unwrap();
    write.commit().await.unwrap();

    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes").fetch_one(&mut *read).await.unwrap();
    assert_eq!(before, after, "a read transaction must not see rows committed after it started");
    let rejected = sqlx::query("DELETE FROM nodes WHERE path = '/late.md'").execute(&mut *read).await;
    assert!(rejected.is_err(), "read transactions are READ ONLY");
}

#[tokio::test]
async fn generated_name_is_the_last_segment() {
    let db = Db::connect(&common::env().app_db_url, 4).await.unwrap();
    let tenant = Uuid::new_v4();
    let root = insert_root(&db, tenant).await;
    let mut tx = db.tenant_tx(tenant).await.unwrap();
    sqlx::query(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content, content_sha256, size_bytes, created_by, modified_by)
         VALUES ($1, '/a/b.md', 'file', $2, 'x', '\\x00', 1, 't', 't')",
    )
    .bind(tenant)
    .bind(root)
    .execute(&mut *tx)
    .await
    .unwrap();
    let name: String = sqlx::query_scalar("SELECT name FROM nodes WHERE path = '/a/b.md'")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(name, "b.md");
}
```

- [ ] **Step 6: Run the tests**

Run: `cargo test -p mindmount-server --test schema`
Expected: all 5 pass. Docker must be running. The first run pulls `postgres:16-alpine` and `adobe/s3mock:4.7.0`.

If a test fails, fix the migration or `db.rs`. Don't weaken the assertions: they are the isolation guarantee.

- [ ] **Step 7: Add docker-compose for local runs**

`apps/mindmount/docker-compose.yml`:

```yaml
services:
  postgres:
    image: postgres:16-alpine
    environment:
      POSTGRES_PASSWORD: postgres
      POSTGRES_DB: mindmount
    ports: ["5433:5432"]
    healthcheck:
      test: ["CMD", "pg_isready", "-U", "postgres"]
      interval: 2s
      retries: 30

  s3:
    image: adobe/s3mock:4.7.0
    environment:
      initialBuckets: mindmount
      JAVA_TOOL_OPTIONS: -Xmx192m -XX:MaxMetaspaceSize=128m
    ports: ["9090:9090"]
```

The `mindmount` service is added to this file in Task 7.

- [ ] **Step 8: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): schema with RLS and hash partitions, Db, test environment

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 5: `BlobStore` trait and `S3BlobStore`

**Files:**
- Create: `crates/mindmount-server/src/blobs/mod.rs`, `src/blobs/s3.rs`
- Modify: `crates/mindmount-server/src/lib.rs` (add `pub mod blobs;`)
- Create: `crates/mindmount-server/tests/blobs.rs`

**Interfaces:**
- Consumes: `config::{BlobConfig, BlobBackend, Limits}`, `error::AppError`.
- Produces: `mindmount_server::blobs::{BlobStore, BlobUpload, BlobKey, BlobError, BlobMeta, ByteRange, ByteStream, build_blob_store}`.
  - `BlobKey::for_new_blob(prefix: &str, tenant: Uuid) -> BlobKey` (`{prefix}/tenants/{tenant}/blobs/{uuid}`)
  - `BlobKey::from_stored(String) -> BlobKey`, `BlobKey::as_str(&self) -> &str`
  - `BlobStore` methods:
    - `start_upload(&self, &BlobKey) -> Result<Box<dyn BlobUpload>, BlobError>`
    - `get(&self, &BlobKey, Option<ByteRange>) -> Result<ByteStream, BlobError>`
    - `head(&self, &BlobKey) -> Result<Option<BlobMeta>, BlobError>`
    - `delete(&self, &BlobKey) -> Result<(), BlobError>`
    - `presign_get(&self, &BlobKey, Duration) -> Result<String, BlobError>`
  - `BlobUpload` methods: `write(&mut self, Bytes)`, `finish(self: Box<Self>)`, `abort(self: Box<Self>)`.
  - `ByteRange { start: u64, end_exclusive: u64 }`, `BlobMeta { size: u64 }`.
  - `build_blob_store(&BlobConfig, &Limits) -> Result<Arc<dyn BlobStore>, BlobError>`.
  - `From<BlobError> for AppError`: `NotFound` becomes `internal`, `Storage` becomes `unavailable`.

The spec sketches the trait with `put(key, ByteStream)`. This plan uses an incremental
`BlobUpload` instead, because ingest (Task 10) must decide inline-or-blob and hash while it
streams. The behaviour is the same.

- [ ] **Step 1: Add dependencies**

```bash
cd crates/mindmount-server
cargo add object_store --features aws
cargo add async-trait bytes futures http
cd ../..
```

- [ ] **Step 2: Write the failing integration tests**

`tests/blobs.rs`:

```rust
mod common;

use std::time::Duration;

use mindmount_server::blobs::{BlobKey, ByteRange, build_blob_store};
use mindmount_server::config::{BlobBackend, BlobConfig, Limits};
use bytes::Bytes;
use futures::TryStreamExt;
use uuid::Uuid;

fn store() -> std::sync::Arc<dyn mindmount_server::blobs::BlobStore> {
    let env = common::env();
    let config = BlobConfig {
        backend: BlobBackend::S3,
        bucket: env.bucket.clone(),
        region: "us-east-1".into(),
        endpoint: Some(env.s3_endpoint.clone()),
        force_path_style: true,
        prefix: "test".into(),
    };
    build_blob_store(&config, &Limits::default()).unwrap()
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

#[tokio::test]
async fn uploads_in_parts_and_reads_back() {
    let store = store();
    let key = BlobKey::for_new_blob("test", Uuid::new_v4());
    let data = pattern(20 * 1024 * 1024);

    let mut upload = store.start_upload(&key).await.unwrap();
    for chunk in data.chunks(1024 * 1024) {
        upload.write(Bytes::copy_from_slice(chunk)).await.unwrap();
    }
    upload.finish().await.unwrap();

    assert_eq!(store.head(&key).await.unwrap().unwrap().size, data.len() as u64);
    let body: Vec<u8> = store.get(&key, None).await.unwrap().map_ok(|b| b.to_vec()).try_concat().await.unwrap();
    assert_eq!(body, data);

    let range = ByteRange { start: 10, end_exclusive: 20 };
    let part: Vec<u8> = store.get(&key, Some(range)).await.unwrap().map_ok(|b| b.to_vec()).try_concat().await.unwrap();
    assert_eq!(part, data[10..20]);
}

#[tokio::test]
async fn abort_leaves_no_object() {
    let store = store();
    let key = BlobKey::for_new_blob("test", Uuid::new_v4());
    let mut upload = store.start_upload(&key).await.unwrap();
    upload.write(Bytes::from_static(b"partial")).await.unwrap();
    upload.abort().await.unwrap();
    assert!(store.head(&key).await.unwrap().is_none());
}

#[tokio::test]
async fn delete_is_idempotent_and_presign_names_the_key() {
    let store = store();
    let key = BlobKey::for_new_blob("test", Uuid::new_v4());
    let mut upload = store.start_upload(&key).await.unwrap();
    upload.write(Bytes::from_static(b"hello")).await.unwrap();
    upload.finish().await.unwrap();

    let url = store.presign_get(&key, Duration::from_secs(60)).await.unwrap();
    assert!(url.contains(key.as_str()), "{url}");

    store.delete(&key).await.unwrap();
    store.delete(&key).await.unwrap();
    assert!(store.head(&key).await.unwrap().is_none());
}
```

- [ ] **Step 3: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test blobs`
Expected: compile errors (`blobs` module missing).

- [ ] **Step 4: Implement the trait**

`src/blobs/mod.rs`:

```rust
mod s3;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::BoxStream;
use uuid::Uuid;

use crate::config::{BlobBackend, BlobConfig, Limits};
use crate::error::AppError;
pub use s3::S3BlobStore;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BlobKey(String);

impl BlobKey {
    /// A fresh random key. Content is addressed by the `blobs` table, not by the key.
    pub fn for_new_blob(prefix: &str, tenant: Uuid) -> Self {
        Self(format!("{prefix}/tenants/{tenant}/blobs/{}", Uuid::new_v4()))
    }

    pub fn from_stored(key: String) -> Self {
        Self(key)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BlobError {
    #[error("object not found")]
    NotFound,
    #[error("object storage error: {0}")]
    Storage(String),
}

impl From<BlobError> for AppError {
    fn from(error: BlobError) -> Self {
        match error {
            BlobError::NotFound => AppError::internal("blob object missing from storage"),
            BlobError::Storage(message) => AppError::unavailable(message),
        }
    }
}

pub type ByteStream = BoxStream<'static, Result<Bytes, BlobError>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub end_exclusive: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobMeta {
    pub size: u64,
}

#[async_trait]
pub trait BlobUpload: Send {
    async fn write(&mut self, chunk: Bytes) -> Result<(), BlobError>;
    async fn finish(self: Box<Self>) -> Result<(), BlobError>;
    async fn abort(self: Box<Self>) -> Result<(), BlobError>;
}

#[async_trait]
pub trait BlobStore: Send + Sync {
    async fn start_upload(&self, key: &BlobKey) -> Result<Box<dyn BlobUpload>, BlobError>;
    async fn get(&self, key: &BlobKey, range: Option<ByteRange>) -> Result<ByteStream, BlobError>;
    async fn head(&self, key: &BlobKey) -> Result<Option<BlobMeta>, BlobError>;
    async fn delete(&self, key: &BlobKey) -> Result<(), BlobError>;
    async fn presign_get(&self, key: &BlobKey, ttl: Duration) -> Result<String, BlobError>;
}

pub fn build_blob_store(config: &BlobConfig, limits: &Limits) -> Result<Arc<dyn BlobStore>, BlobError> {
    match config.backend {
        BlobBackend::S3 => Ok(Arc::new(S3BlobStore::new(config, limits)?)),
    }
}
```

`src/blobs/s3.rs`:

```rust
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::{StreamExt, TryStreamExt};
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::path::Path;
use object_store::signer::Signer;
use object_store::{GetOptions, GetRange, ObjectStore, WriteMultipart};

use super::{BlobError, BlobKey, BlobMeta, BlobStore, BlobUpload, ByteRange, ByteStream};
use crate::config::{BlobConfig, Limits};

pub struct S3BlobStore {
    store: Arc<AmazonS3>,
    part_bytes: usize,
    parts_in_flight: usize,
}

fn map_error(error: object_store::Error) -> BlobError {
    match error {
        object_store::Error::NotFound { .. } => BlobError::NotFound,
        other => BlobError::Storage(other.to_string()),
    }
}

impl S3BlobStore {
    /// Credentials come from the standard AWS environment chain, never from the config file.
    pub fn new(config: &BlobConfig, limits: &Limits) -> Result<Self, BlobError> {
        let mut builder = AmazonS3Builder::from_env()
            .with_bucket_name(&config.bucket)
            .with_region(&config.region)
            .with_virtual_hosted_style_request(!config.force_path_style);
        if let Some(endpoint) = &config.endpoint {
            builder = builder.with_endpoint(endpoint).with_allow_http(endpoint.starts_with("http://"));
        }
        let store = builder.build().map_err(map_error)?;
        Ok(Self {
            store: Arc::new(store),
            part_bytes: limits.upload_part_bytes,
            parts_in_flight: limits.upload_parts_in_flight,
        })
    }
}

struct S3Upload {
    writer: WriteMultipart,
    /// Parts already sent and not yet acknowledged; one more part is always being filled.
    max_pending_parts: usize,
}

#[async_trait]
impl BlobUpload for S3Upload {
    async fn write(&mut self, chunk: Bytes) -> Result<(), BlobError> {
        self.writer.wait_for_capacity(self.max_pending_parts).await.map_err(map_error)?;
        self.writer.put(chunk);
        Ok(())
    }

    async fn finish(self: Box<Self>) -> Result<(), BlobError> {
        self.writer.finish().await.map(|_| ()).map_err(map_error)
    }

    async fn abort(self: Box<Self>) -> Result<(), BlobError> {
        self.writer.abort().await.map_err(map_error)
    }
}

#[async_trait]
impl BlobStore for S3BlobStore {
    async fn start_upload(&self, key: &BlobKey) -> Result<Box<dyn BlobUpload>, BlobError> {
        let upload = self.store.put_multipart(&Path::from(key.as_str())).await.map_err(map_error)?;
        Ok(Box::new(S3Upload {
            writer: WriteMultipart::new_with_chunk_size(upload, self.part_bytes),
            max_pending_parts: self.parts_in_flight.saturating_sub(1).max(1),
        }))
    }

    async fn get(&self, key: &BlobKey, range: Option<ByteRange>) -> Result<ByteStream, BlobError> {
        let options = GetOptions {
            range: range.map(|r| GetRange::Bounded(r.start..r.end_exclusive)),
            ..GetOptions::default()
        };
        let result = self.store.get_opts(&Path::from(key.as_str()), options).await.map_err(map_error)?;
        Ok(result.into_stream().map_err(map_error).boxed())
    }

    async fn head(&self, key: &BlobKey) -> Result<Option<BlobMeta>, BlobError> {
        match self.store.head(&Path::from(key.as_str())).await {
            Ok(meta) => Ok(Some(BlobMeta { size: meta.size as u64 })),
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(other) => Err(map_error(other)),
        }
    }

    async fn delete(&self, key: &BlobKey) -> Result<(), BlobError> {
        match self.store.delete(&Path::from(key.as_str())).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(other) => Err(map_error(other)),
        }
    }

    async fn presign_get(&self, key: &BlobKey, ttl: Duration) -> Result<String, BlobError> {
        let url = self
            .store
            .signed_url(http::Method::GET, &Path::from(key.as_str()), ttl)
            .await
            .map_err(map_error)?;
        Ok(url.to_string())
    }
}
```

Add `pub mod blobs;` to `src/lib.rs`.

If `cargo build` reports that `object_store`'s `signed_url` expects a different `Method` type, use the `http` version that `object_store` re-exports or depends on: run `cargo tree -i http` and align the `http` dependency with it.

- [ ] **Step 5: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test blobs`
Expected: 3 tests pass.

- [ ] **Step 6: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): BlobStore trait with streaming S3 implementation

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 6: Authentication (`Caller`, open mode, JWT, development keys)

**Files:**
- Create: `crates/mindmount-server/src/auth/mod.rs`, `auth/open.rs`, `auth/jwt.rs`, `auth/dev.rs`
- Modify: `crates/mindmount-server/src/lib.rs` (add `pub mod auth;`)

**Interfaces:**
- Consumes: `config::{AuthConfig, AuthMode, IssuerConfig}`, `error::{AppError, AppResult}`, `mindmount_proto::path::FsPath`.
- Produces:
  - `Caller` fields: `tenant: String`, `principal: String`, `groups: Vec<String>`, `scopes: Scopes`, `paths: Option<Vec<FsPath>>`, `root: bool`. Methods:
    - `Caller::root(tenant: String) -> Caller`
    - `require_read(&self) -> AppResult<()>`, `require_write(&self) -> AppResult<()>`, `require_admin(&self) -> AppResult<()>`
    - `bypasses_acl(&self) -> bool` (root or admin)
  - `Scopes { read: bool, write: bool, admin: bool }`, `Scopes::parse(&str)`, `Scopes::all()`.
  - `trait Authenticate: Send + Sync`, with `fn authenticate(&self, headers: &HeaderMap) -> AppResult<Caller>` and `fn mode(&self) -> AuthMode`.
  - `build_authenticator(&AuthConfig) -> anyhow::Result<Arc<dyn Authenticate>>` (async).
  - `open::{OpenAuthenticator, TENANT_HEADER, PRINCIPAL_HEADER, GROUPS_HEADER, SCOPE_HEADER, DEFAULT_TENANT}`
  - `jwt::{JwtAuthenticator, IssuerKeys}`:
    - `IssuerKeys::from_public_pem(issuer, audience, pem: &str) -> anyhow::Result<IssuerKeys>`
    - `JwtAuthenticator::new(Vec<Arc<IssuerKeys>>, allow_hs256: bool)`
  - `dev::{DevKeyPair, generate_keypair() -> DevKeyPair, TokenRequest, mint_token(private_pem: &str, &TokenRequest) -> anyhow::Result<String>}`
  - `TokenRequest` fields: `issuer`, `audience`, `tenant`, `subject`, `groups: Vec<String>`, `scope: String`, `paths: Option<Vec<String>>`, `expires_at: i64` (unix seconds).

- [ ] **Step 1: Add dependencies**

```bash
cd crates/mindmount-server
cargo add jsonwebtoken --features rust_crypto
cargo add ed25519-dalek --features pkcs8,pem
cargo add rand anyhow base64
cargo add reqwest --features json
cd ../..
```

If `cargo add jsonwebtoken --features rust_crypto` fails because the resolved major version is 9 (which has no backend features), run plain `cargo add jsonwebtoken` instead.

- [ ] **Step 2: Write the failing tests**

`src/auth/mod.rs` gets the module declarations (Step 4). Write the tests first, at the bottom of `src/auth/jwt.rs`:

```rust
#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::http::{HeaderMap, HeaderValue, header};
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    use super::*;
    use crate::auth::Authenticate;
    use crate::auth::dev::{TokenRequest, generate_keypair, mint_token};

    const ISSUER: &str = "https://issuer.test";
    const AUDIENCE: &str = "mindmount";

    fn now() -> i64 {
        chrono::Utc::now().timestamp()
    }

    fn request(expires_at: i64) -> TokenRequest {
        TokenRequest {
            issuer: ISSUER.into(),
            audience: AUDIENCE.into(),
            tenant: "acme".into(),
            subject: "user_1".into(),
            groups: vec!["team_a".into()],
            scope: "fs:read fs:write".into(),
            paths: Some(vec!["/conversations/c-1".into()]),
            expires_at,
        }
    }

    fn bearer(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, HeaderValue::from_str(&format!("Bearer {token}")).unwrap());
        headers
    }

    fn authenticator(public_pem: &str, audience: &str) -> JwtAuthenticator {
        let keys = IssuerKeys::from_public_pem(ISSUER.into(), audience.into(), public_pem).unwrap();
        JwtAuthenticator::new(vec![Arc::new(keys)], false)
    }

    #[test]
    fn accepts_a_valid_token() {
        let keys = generate_keypair();
        let token = mint_token(&keys.private_pem, &request(now() + 300)).unwrap();
        let caller = authenticator(&keys.public_pem, AUDIENCE).authenticate(&bearer(&token)).unwrap();
        assert_eq!(caller.tenant, "acme");
        assert_eq!(caller.principal, "user_1");
        assert_eq!(caller.groups, vec!["team_a".to_string()]);
        assert!(caller.scopes.read && caller.scopes.write && !caller.scopes.admin);
        assert_eq!(caller.paths.unwrap()[0].as_str(), "/conversations/c-1");
        assert!(!caller.root);
    }

    #[test]
    fn rejects_expired_wrong_audience_and_missing_tokens() {
        let keys = generate_keypair();
        let expired = mint_token(&keys.private_pem, &request(now() - 600)).unwrap();
        assert!(authenticator(&keys.public_pem, AUDIENCE).authenticate(&bearer(&expired)).is_err());

        let valid = mint_token(&keys.private_pem, &request(now() + 300)).unwrap();
        assert!(authenticator(&keys.public_pem, "other").authenticate(&bearer(&valid)).is_err());
        assert!(authenticator(&keys.public_pem, AUDIENCE).authenticate(&HeaderMap::new()).is_err());
    }

    #[test]
    fn rejects_a_token_signed_by_another_key() {
        let signer = generate_keypair();
        let other = generate_keypair();
        let token = mint_token(&signer.private_pem, &request(now() + 300)).unwrap();
        assert!(authenticator(&other.public_pem, AUDIENCE).authenticate(&bearer(&token)).is_err());
    }

    #[test]
    fn rejects_alg_none_and_unconfigured_hs256() {
        let keys = generate_keypair();
        let claims = URL_SAFE_NO_PAD.encode(
            serde_json::json!({"iss": ISSUER, "aud": AUDIENCE, "exp": now() + 300,
                               "sub": "x", "tenant": "t", "scope": "fs:admin"}).to_string(),
        );
        let none = format!("{}.{claims}.", URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#));
        assert!(authenticator(&keys.public_pem, AUDIENCE).authenticate(&bearer(&none)).is_err());

        let hs = jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
            &serde_json::json!({"iss": ISSUER, "aud": AUDIENCE, "exp": now() + 300,
                                "sub": "x", "tenant": "t", "scope": "fs:admin"}),
            &jsonwebtoken::EncodingKey::from_secret(b"secret"),
        )
        .unwrap();
        assert!(authenticator(&keys.public_pem, AUDIENCE).authenticate(&bearer(&hs)).is_err());
    }
}
```

At the bottom of `src/auth/open.rs`:

```rust
#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue};

    use super::*;
    use crate::auth::Authenticate;

    #[test]
    fn no_headers_is_root_in_the_default_tenant() {
        let caller = OpenAuthenticator.authenticate(&HeaderMap::new()).unwrap();
        assert!(caller.root);
        assert_eq!(caller.tenant, DEFAULT_TENANT);
        assert!(caller.bypasses_acl());
    }

    #[test]
    fn identity_headers_behave_like_claims() {
        let mut headers = HeaderMap::new();
        headers.insert(TENANT_HEADER, HeaderValue::from_static("acme"));
        headers.insert(PRINCIPAL_HEADER, HeaderValue::from_static("alice"));
        headers.insert(GROUPS_HEADER, HeaderValue::from_static("team_a, team_b"));
        headers.insert(SCOPE_HEADER, HeaderValue::from_static("fs:read"));
        let caller = OpenAuthenticator.authenticate(&headers).unwrap();
        assert!(!caller.root);
        assert_eq!(caller.principal, "alice");
        assert_eq!(caller.groups, vec!["team_a".to_string(), "team_b".to_string()]);
        assert!(caller.scopes.read && !caller.scopes.write);
        assert!(caller.require_write().is_err());
    }

    #[test]
    fn principal_without_scope_header_gets_read_and_write() {
        let mut headers = HeaderMap::new();
        headers.insert(PRINCIPAL_HEADER, HeaderValue::from_static("bob"));
        let caller = OpenAuthenticator.authenticate(&headers).unwrap();
        assert!(caller.scopes.read && caller.scopes.write && !caller.scopes.admin);
    }
}
```

- [ ] **Step 3: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server auth`
Expected: compile errors (`auth` module missing).

- [ ] **Step 4: Implement `auth/mod.rs`**

```rust
pub mod dev;
pub mod jwt;
pub mod open;

use std::sync::Arc;

use mindmount_proto::path::FsPath;
use axum::http::HeaderMap;

use crate::config::{AuthConfig, AuthMode};
use crate::error::{AppError, AppResult};

pub const ROOT_PRINCIPAL: &str = "root";
const SCOPE_READ: &str = "fs:read";
const SCOPE_WRITE: &str = "fs:write";
const SCOPE_ADMIN: &str = "fs:admin";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Scopes {
    pub read: bool,
    pub write: bool,
    pub admin: bool,
}

impl Scopes {
    pub fn parse(raw: &str) -> Self {
        let mut scopes = Self::default();
        for scope in raw.split_whitespace() {
            match scope {
                SCOPE_READ => scopes.read = true,
                SCOPE_WRITE => scopes.write = true,
                SCOPE_ADMIN => scopes.admin = true,
                _ => {}
            }
        }
        scopes
    }

    pub fn all() -> Self {
        Self { read: true, write: true, admin: true }
    }
}

#[derive(Debug, Clone)]
pub struct Caller {
    pub tenant: String,
    pub principal: String,
    pub groups: Vec<String>,
    pub scopes: Scopes,
    /// Allowed path prefixes from the token; `None` means unrestricted.
    pub paths: Option<Vec<FsPath>>,
    /// Open mode without identity headers: no ACL, no restrictions.
    pub root: bool,
}

impl Caller {
    pub fn root(tenant: String) -> Self {
        Self {
            tenant,
            principal: ROOT_PRINCIPAL.to_owned(),
            groups: Vec::new(),
            scopes: Scopes::all(),
            paths: None,
            root: true,
        }
    }

    pub fn bypasses_acl(&self) -> bool {
        self.root || self.scopes.admin
    }

    pub fn require_read(&self) -> AppResult<()> {
        if self.scopes.read || self.bypasses_acl() { Ok(()) } else { Err(AppError::forbidden("token lacks fs:read")) }
    }

    pub fn require_write(&self) -> AppResult<()> {
        if self.scopes.write || self.bypasses_acl() { Ok(()) } else { Err(AppError::forbidden("token lacks fs:write")) }
    }

    pub fn require_admin(&self) -> AppResult<()> {
        if self.bypasses_acl() { Ok(()) } else { Err(AppError::forbidden("token lacks fs:admin")) }
    }
}

pub trait Authenticate: Send + Sync {
    fn authenticate(&self, headers: &HeaderMap) -> AppResult<Caller>;
    fn mode(&self) -> AuthMode;
}

pub async fn build_authenticator(config: &AuthConfig) -> anyhow::Result<Arc<dyn Authenticate>> {
    match config.mode {
        AuthMode::None => {
            tracing::warn!("AUTH MODE IS NONE: the API is fully open; every request without identity headers runs as root");
            Ok(Arc::new(open::OpenAuthenticator))
        }
        AuthMode::Jwt => Ok(Arc::new(jwt::JwtAuthenticator::from_config(config).await?)),
    }
}
```

`require_write` and `require_admin` deliberately treat admin as a superset: an `fs:admin`
token may read and write. ACL checks (Task 9) are what `bypasses_acl` skips. `paths` still
applies to admins.

- [ ] **Step 5: Implement `auth/open.rs`**

```rust
use axum::http::HeaderMap;

use super::{Authenticate, Caller, Scopes};
use crate::config::AuthMode;
use crate::error::{AppError, AppResult};

pub const TENANT_HEADER: &str = "x-mindmount-tenant";
pub const PRINCIPAL_HEADER: &str = "x-mindmount-principal";
pub const GROUPS_HEADER: &str = "x-mindmount-groups";
pub const SCOPE_HEADER: &str = "x-mindmount-scope";
pub const DEFAULT_TENANT: &str = "default";
const DEFAULT_IDENTITY_SCOPE: &str = "fs:read fs:write";
const MAX_TENANT_ID_BYTES: usize = 255;

pub struct OpenAuthenticator;

fn header<'a>(headers: &'a HeaderMap, name: &str) -> AppResult<Option<&'a str>> {
    headers
        .get(name)
        .map(|value| value.to_str().map_err(|_| AppError::invalid_request(format!("{name} must be ASCII"))))
        .transpose()
}

impl Authenticate for OpenAuthenticator {
    fn authenticate(&self, headers: &HeaderMap) -> AppResult<Caller> {
        let tenant = header(headers, TENANT_HEADER)?.unwrap_or(DEFAULT_TENANT).trim().to_owned();
        if tenant.is_empty() || tenant.len() > MAX_TENANT_ID_BYTES {
            return Err(AppError::invalid_request("invalid tenant header"));
        }
        let Some(principal) = header(headers, PRINCIPAL_HEADER)? else {
            return Ok(Caller::root(tenant));
        };
        let groups = header(headers, GROUPS_HEADER)?
            .map(|raw| raw.split(',').map(str::trim).filter(|g| !g.is_empty()).map(str::to_owned).collect())
            .unwrap_or_default();
        let scopes = Scopes::parse(header(headers, SCOPE_HEADER)?.unwrap_or(DEFAULT_IDENTITY_SCOPE));
        Ok(Caller { tenant, principal: principal.to_owned(), groups, scopes, paths: None, root: false })
    }

    fn mode(&self) -> AuthMode {
        AuthMode::None
    }
}
```

- [ ] **Step 6: Implement `auth/dev.rs`**

```rust
use ed25519_dalek::SigningKey;
use ed25519_dalek::pkcs8::spki::der::pem::LineEnding;
use ed25519_dalek::pkcs8::{EncodePrivateKey, EncodePublicKey};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::json;

pub struct DevKeyPair {
    pub private_pem: String,
    pub public_pem: String,
}

pub fn generate_keypair() -> DevKeyPair {
    let secret: [u8; 32] = rand::random();
    let signing_key = SigningKey::from_bytes(&secret);
    DevKeyPair {
        private_pem: signing_key.to_pkcs8_pem(LineEnding::LF).expect("encode private key").to_string(),
        public_pem: signing_key.verifying_key().to_public_key_pem(LineEnding::LF).expect("encode public key"),
    }
}

pub struct TokenRequest {
    pub issuer: String,
    pub audience: String,
    pub tenant: String,
    pub subject: String,
    pub groups: Vec<String>,
    pub scope: String,
    pub paths: Option<Vec<String>>,
    pub expires_at: i64,
}

pub fn mint_token(private_pem: &str, request: &TokenRequest) -> anyhow::Result<String> {
    let key = EncodingKey::from_ed_pem(private_pem.as_bytes())?;
    let mut claims = json!({
        "iss": request.issuer,
        "aud": request.audience,
        "exp": request.expires_at,
        "iat": chrono::Utc::now().timestamp(),
        "sub": request.subject,
        "tenant": request.tenant,
        "groups": request.groups,
        "scope": request.scope,
    });
    if let Some(paths) = &request.paths {
        claims["paths"] = json!(paths);
    }
    Ok(jsonwebtoken::encode(&Header::new(Algorithm::EdDSA), &claims, &key)?)
}
```

- [ ] **Step 7: Implement `auth/jwt.rs`**

Put this above the tests:

```rust
use std::sync::{Arc, RwLock};
use std::time::Duration;

use mindmount_proto::path::FsPath;
use axum::http::{HeaderMap, header};
use jsonwebtoken::jwk::{AlgorithmParameters, JwkSet, KeyAlgorithm};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use serde::Deserialize;

use super::{Authenticate, Caller, Scopes};
use crate::config::{AuthConfig, AuthMode, IssuerConfig};
use crate::error::{AppError, AppResult};

const CLOCK_SKEW_SECS: u64 = 60;
const JWKS_REFRESH: Duration = Duration::from_secs(600);
const ASYMMETRIC_ALGORITHMS: [Algorithm; 3] = [Algorithm::EdDSA, Algorithm::ES256, Algorithm::RS256];

#[derive(Deserialize)]
struct Claims {
    sub: String,
    tenant: String,
    #[serde(default)]
    groups: Vec<String>,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    paths: Option<Vec<String>>,
}

struct VerifyKey {
    kid: Option<String>,
    algorithm: Algorithm,
    key: DecodingKey,
}

pub struct IssuerKeys {
    issuer: String,
    audience: String,
    keys: RwLock<Vec<VerifyKey>>,
}

impl IssuerKeys {
    pub fn from_public_pem(issuer: String, audience: String, pem: &str) -> anyhow::Result<Self> {
        let key = pem_key(pem)?;
        Ok(Self { issuer, audience, keys: RwLock::new(vec![key]) })
    }

    fn from_hs256_secret(issuer: String, audience: String, secret: &[u8]) -> Self {
        let key = VerifyKey { kid: None, algorithm: Algorithm::HS256, key: DecodingKey::from_secret(secret) };
        Self { issuer, audience, keys: RwLock::new(vec![key]) }
    }

    fn replace_keys(&self, keys: Vec<VerifyKey>) {
        *self.keys.write().expect("issuer keys lock") = keys;
    }
}

fn pem_key(pem: &str) -> anyhow::Result<VerifyKey> {
    let bytes = pem.as_bytes();
    if let Ok(key) = DecodingKey::from_ed_pem(bytes) {
        return Ok(VerifyKey { kid: None, algorithm: Algorithm::EdDSA, key });
    }
    if let Ok(key) = DecodingKey::from_ec_pem(bytes) {
        return Ok(VerifyKey { kid: None, algorithm: Algorithm::ES256, key });
    }
    if let Ok(key) = DecodingKey::from_rsa_pem(bytes) {
        return Ok(VerifyKey { kid: None, algorithm: Algorithm::RS256, key });
    }
    anyhow::bail!("unsupported public key: expected an Ed25519, P-256, or RSA PEM")
}

fn jwks_keys(set: &JwkSet) -> Vec<VerifyKey> {
    set.keys
        .iter()
        .filter_map(|jwk| {
            let algorithm = match (jwk.common.key_algorithm, &jwk.algorithm) {
                (Some(KeyAlgorithm::EdDSA), _) | (None, AlgorithmParameters::OctetKeyPair(_)) => Algorithm::EdDSA,
                (Some(KeyAlgorithm::ES256), _) | (None, AlgorithmParameters::EllipticCurve(_)) => Algorithm::ES256,
                (Some(KeyAlgorithm::RS256), _) | (None, AlgorithmParameters::RSA(_)) => Algorithm::RS256,
                _ => return None,
            };
            let key = DecodingKey::from_jwk(jwk).ok()?;
            Some(VerifyKey { kid: jwk.common.key_id.clone(), algorithm, key })
        })
        .collect()
}

async fn fetch_jwks(url: &str) -> anyhow::Result<Vec<VerifyKey>> {
    let set: JwkSet = reqwest::get(url).await?.error_for_status()?.json().await?;
    Ok(jwks_keys(&set))
}

pub struct JwtAuthenticator {
    issuers: Vec<Arc<IssuerKeys>>,
    allow_hs256: bool,
}

impl JwtAuthenticator {
    pub fn new(issuers: Vec<Arc<IssuerKeys>>, allow_hs256: bool) -> Self {
        Self { issuers, allow_hs256 }
    }

    pub async fn from_config(config: &AuthConfig) -> anyhow::Result<Self> {
        anyhow::ensure!(!config.issuers.is_empty(), "auth.mode = jwt needs at least one [[auth.issuers]]");
        let mut issuers = Vec::new();
        for issuer in &config.issuers {
            issuers.push(load_issuer(issuer, config.allow_hs256).await?);
        }
        Ok(Self::new(issuers, config.allow_hs256))
    }

    fn algorithm_allowed(&self, algorithm: Algorithm) -> bool {
        ASYMMETRIC_ALGORITHMS.contains(&algorithm) || (self.allow_hs256 && algorithm == Algorithm::HS256)
    }

    fn verify(&self, token: &str) -> Option<Claims> {
        let header = decode_header(token).ok()?;
        if !self.algorithm_allowed(header.alg) {
            return None;
        }
        for issuer in &self.issuers {
            let keys = issuer.keys.read().expect("issuer keys lock");
            let candidates = keys
                .iter()
                .filter(|k| k.algorithm == header.alg)
                .filter(|k| header.kid.is_none() || k.kid.is_none() || k.kid == header.kid);
            for candidate in candidates {
                let mut validation = Validation::new(header.alg);
                validation.set_issuer(&[&issuer.issuer]);
                validation.set_audience(&[&issuer.audience]);
                validation.set_required_spec_claims(&["exp", "iss", "aud"]);
                validation.leeway = CLOCK_SKEW_SECS;
                if let Ok(data) = decode::<Claims>(token, &candidate.key, &validation) {
                    return Some(data.claims);
                }
            }
        }
        None
    }
}

/// Returns an `Arc` because a JWKS issuer is shared with its background refresher.
async fn load_issuer(config: &IssuerConfig, allow_hs256: bool) -> anyhow::Result<Arc<IssuerKeys>> {
    if let Some(file) = &config.public_key_file {
        let pem = std::fs::read_to_string(file)?;
        return Ok(Arc::new(IssuerKeys::from_public_pem(config.issuer.clone(), config.audience.clone(), &pem)?));
    }
    if let Some(url) = &config.jwks_url {
        let keys = Arc::new(IssuerKeys {
            issuer: config.issuer.clone(),
            audience: config.audience.clone(),
            keys: RwLock::new(fetch_jwks(url).await?),
        });
        spawn_jwks_refresh(Arc::clone(&keys), url.clone());
        return Ok(keys);
    }
    if let (true, Some(env_name)) = (allow_hs256, &config.hs256_secret_env) {
        let secret = std::env::var(env_name)?;
        return Ok(Arc::new(IssuerKeys::from_hs256_secret(
            config.issuer.clone(),
            config.audience.clone(),
            secret.as_bytes(),
        )));
    }
    anyhow::bail!("issuer {} needs public_key_file, jwks_url, or (with allow_hs256) hs256_secret_env", config.issuer)
}

fn spawn_jwks_refresh(keys: Arc<IssuerKeys>, url: String) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(JWKS_REFRESH);
        interval.tick().await;
        loop {
            interval.tick().await;
            match fetch_jwks(&url).await {
                Ok(fresh) if !fresh.is_empty() => keys.replace_keys(fresh),
                Ok(_) => tracing::warn!(%url, "JWKS returned no usable keys; keeping previous keys"),
                Err(error) => tracing::warn!(%url, %error, "JWKS refresh failed; keeping previous keys"),
            }
        }
    });
}

fn bearer_token(headers: &HeaderMap) -> AppResult<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or_else(|| AppError::unauthenticated("missing bearer token"))
}

impl Authenticate for JwtAuthenticator {
    fn authenticate(&self, headers: &HeaderMap) -> AppResult<Caller> {
        let token = bearer_token(headers)?;
        let claims = self.verify(token).ok_or_else(|| AppError::unauthenticated("invalid or expired token"))?;
        let paths = claims
            .paths
            .map(|raw| raw.iter().map(|p| FsPath::parse(p)).collect::<Result<Vec<_>, _>>())
            .transpose()
            .map_err(|_| AppError::unauthenticated("token has an invalid paths claim"))?;
        Ok(Caller {
            tenant: claims.tenant,
            principal: claims.sub,
            groups: claims.groups,
            scopes: Scopes::parse(&claims.scope),
            paths,
            root: false,
        })
    }

    fn mode(&self) -> AuthMode {
        AuthMode::Jwt
    }
}
```

- [ ] **Step 8: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server auth`
Expected: 7 tests pass (4 JWT, 3 open mode).

- [ ] **Step 9: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): JWT and open-mode authentication with dev key minting

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 7: Tenancy (implicit creation and the root anchor)

**Files:**
- Create: `crates/mindmount-server/src/tenancy.rs`
- Modify: `crates/mindmount-server/src/lib.rs` (add `pub mod tenancy;`)
- Create: `crates/mindmount-server/tests/tenancy.rs`

**Interfaces:**
- Consumes: `db::Db`, `error::AppResult`.
- Produces:
  - `TenantRegistry::new() -> TenantRegistry`
  - `TenantRegistry::resolve(&self, db: &Db, external_id: &str) -> AppResult<Uuid>`
  - `SYSTEM_ACTOR: &str = "system"`

  A new tenant gets a root anchor `/` (`kind = 'dir'`, `acl_node_id = id`) and the entry `tenant:* read+write`.

- [ ] **Step 1: Write the failing tests**

`tests/tenancy.rs`:

```rust
mod common;

use mindmount_server::db::Db;
use mindmount_server::tenancy::TenantRegistry;
use uuid::Uuid;

async fn db() -> Db {
    Db::connect(&common::env().app_db_url, 8).await.unwrap()
}

#[tokio::test]
async fn first_use_creates_tenant_with_root_anchor_and_default_acl() {
    let db = db().await;
    let registry = TenantRegistry::new();
    let external = format!("t-{}", Uuid::new_v4());
    let tenant = registry.resolve(&db, &external).await.unwrap();

    let mut tx = db.tenant_tx(tenant).await.unwrap();
    let (root_id, acl_node_id, kind): (Uuid, Uuid, String) =
        sqlx::query_as("SELECT id, acl_node_id, kind FROM nodes WHERE path = '/'")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(root_id, acl_node_id);
    assert_eq!(kind, "dir");
    let entry: (String, String, bool, bool) = sqlx::query_as(
        "SELECT principal_type, principal_id, can_read, can_write FROM acl_entries WHERE acl_node_id = $1",
    )
    .bind(root_id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(entry, ("tenant".into(), "*".into(), true, true));
}

#[tokio::test]
async fn resolve_is_stable_and_safe_under_concurrency() {
    let db = db().await;
    let external = format!("t-{}", Uuid::new_v4());
    let registries: Vec<TenantRegistry> = (0..8).map(|_| TenantRegistry::new()).collect();
    let ids = futures::future::join_all(registries.iter().map(|r| r.resolve(&db, &external))).await;
    let first = *ids[0].as_ref().unwrap();
    assert!(ids.iter().all(|id| *id.as_ref().unwrap() == first));

    let mut tx = db.tenant_tx(first).await.unwrap();
    let roots: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes WHERE path = '/'")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(roots, 1);
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test tenancy`
Expected: compile error (`tenancy` module missing).

- [ ] **Step 3: Implement `tenancy.rs`**

```rust
use std::collections::HashMap;
use std::sync::RwLock;

use uuid::Uuid;

use crate::db::Db;
use crate::error::AppResult;

pub const SYSTEM_ACTOR: &str = "system";

/// Maps the token's opaque tenant string to its UUID, creating the tenant on first use.
#[derive(Default)]
pub struct TenantRegistry {
    cache: RwLock<HashMap<String, Uuid>>,
}

impl TenantRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn resolve(&self, db: &Db, external_id: &str) -> AppResult<Uuid> {
        if let Some(id) = self.cache.read().expect("tenant cache").get(external_id) {
            return Ok(*id);
        }
        let id = match find(db, external_id).await? {
            Some(id) => id,
            None => create(db, external_id).await?,
        };
        self.cache.write().expect("tenant cache").insert(external_id.to_owned(), id);
        Ok(id)
    }
}

async fn find(db: &Db, external_id: &str) -> AppResult<Option<Uuid>> {
    Ok(sqlx::query_scalar("SELECT id FROM tenants WHERE external_id = $1")
        .bind(external_id)
        .fetch_optional(db.pool())
        .await?)
}

/// Inserts the tenant, its root anchor, and `tenant:* read+write` in one transaction.
/// A concurrent creator waits on the unique index, inserts nothing, and reads the winner.
async fn create(db: &Db, external_id: &str) -> AppResult<Uuid> {
    let mut tx = db.pool().begin().await?;
    let inserted: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO tenants (id, external_id) VALUES ($1, $2)
         ON CONFLICT (external_id) DO NOTHING RETURNING id",
    )
    .bind(Uuid::new_v4())
    .bind(external_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(tenant) = inserted else {
        tx.rollback().await?;
        return find(db, external_id).await?.ok_or_else(|| crate::error::AppError::internal("tenant vanished"));
    };

    sqlx::query("SELECT set_config('mindmount.tenant', $1, true)")
        .bind(tenant.to_string())
        .execute(&mut *tx)
        .await?;
    let root = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO nodes (tenant_id, id, path, kind, acl_node_id, created_by, modified_by)
         VALUES ($1, $2, '/', 'dir', $2, $3, $3)",
    )
    .bind(tenant)
    .bind(root)
    .bind(SYSTEM_ACTOR)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO acl_entries (tenant_id, acl_node_id, principal_type, principal_id, can_read, can_write, granted_by)
         VALUES ($1, $2, 'tenant', '*', true, true, $3)",
    )
    .bind(tenant)
    .bind(root)
    .bind(SYSTEM_ACTOR)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(tenant)
}
```

Add `pub mod tenancy;` to `lib.rs`. Add `futures` as a dev-dependency if it isn't already a dependency (it was added in Task 5).

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test tenancy`
Expected: 2 tests pass.

- [ ] **Step 5: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): implicit tenant creation with root anchor

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 8: App skeleton, `/health`, the CLI, and `TestApp`

**Files:**
- Create: `crates/mindmount-server/src/app.rs`, `src/api/mod.rs`
- Modify: `crates/mindmount-server/src/lib.rs` (add `pub mod app; pub mod api;`)
- Create: `crates/mindmount-cli/Cargo.toml` (via `cargo new`), `crates/mindmount-cli/src/main.rs`
- Modify: `crates/mindmount-server/tests/common/mod.rs` (add `TestApp`, `Actor`, fixtures)
- Create: `crates/mindmount-server/tests/health.rs`
- Modify: `apps/mindmount/docker-compose.yml` (add the `mindmount` service), create `apps/mindmount/Dockerfile`

**Interfaces:**
- Consumes: everything from Tasks 3–7.
- Produces:
  - `AppState` (`Clone`) fields: `config: Arc<Config>`, `db: Db`, `auth: Arc<dyn Authenticate>`, `tenants: Arc<TenantRegistry>`, `blobs: Arc<dyn BlobStore>`, `upload_slots: Arc<tokio::sync::Semaphore>`. Method `AppState::tenant_id(&self, caller: &Caller) -> AppResult<Uuid>`.
  - `app::build_state(Config) -> anyhow::Result<AppState>`, `app::router(AppState) -> Router`, `app::serve_on(TcpListener, AppState) -> anyhow::Result<()>`, `app::serve(Config) -> anyhow::Result<()>`.
  - The `Caller` extractor: `impl FromRequestParts<AppState> for Caller`.
  - `api::routes() -> Router<AppState>`. Later tasks add routes here.
  - Test support:
    - `TestApp::spawn().await`, `TestApp::spawn_with(|config| …).await`
    - `app.root() -> Actor`, `app.user("alice") -> Actor`, and on `Actor`: `.groups("g1,g2")`, `.scope("fs:read")`
    - `Actor::request(Method, url_path) -> reqwest::RequestBuilder`
    - `Actor::put_text(fs_path, body)`, `Actor::get_file(fs_path)`, `Actor::delete_file(fs_path)`
    - `app.tenant_uuid().await -> Uuid`
    - `app.owner_sql(sql, binds)`: runs as the table owner, which bypasses RLS, for fixtures
    - `app.make_carrier(fs_path, &[(principal_type, principal_id, read, write)])`: creates an ACL carrier and repoints inheriting descendants, the same way Plan 2's `PUT /v1/acl` will

- [ ] **Step 1: Add dependencies**

```bash
cd crates/mindmount-server
cargo add tower-http --features request-id,trace
cargo add tracing-subscriber --features env-filter,json
cd ../..
cargo new crates/mindmount-cli
cd crates/mindmount-cli
cargo add mindmount-server --path ../mindmount-server
cargo add clap --features derive,env
cargo add tokio --features full
cargo add anyhow chrono sqlx --features sqlx/runtime-tokio,sqlx/postgres,sqlx/migrate
cd ../..
```

In `crates/mindmount-cli/Cargo.toml`, set the binary name:

```toml
[[bin]]
name = "mindmount"
path = "src/main.rs"
```

- [ ] **Step 2: Write the failing health test**

`tests/health.rs`:

```rust
mod common;

#[tokio::test]
async fn health_reports_auth_mode_and_request_id() {
    let app = common::TestApp::spawn().await;
    let response = app.client.get(app.url("/health")).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.headers().contains_key("x-request-id"));
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["auth_mode"], "none");
}

#[tokio::test]
async fn errors_carry_the_request_id() {
    let app = common::TestApp::spawn().await;
    let response = app
        .client
        .get(app.url("/v1/files/nope"))
        .header("x-request-id", "req-123")
        .send()
        .await
        .unwrap();
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["request_id"], "req-123");
}
```

`errors_carry_the_request_id` passes only after Task 14 adds `GET /v1/files`. Until then it
fails with a 404 that has no JSON body. Mark it `#[ignore = "enabled in Task 14"]` now, and
remove the attribute in Task 14.

- [ ] **Step 3: Implement `app.rs` and `api/mod.rs`**

`src/api/mod.rs`:

```rust
use axum::Router;

use crate::app::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
}
```

`src/app.rs`:

```rust
use std::sync::Arc;

use axum::extract::{FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, header::HeaderName};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::auth::{Authenticate, Caller, build_authenticator};
use crate::blobs::{BlobStore, build_blob_store};
use crate::config::{AuthMode, Config};
use crate::db::Db;
use crate::error::{AppError, AppResult, REQUEST_ID};
use crate::tenancy::TenantRegistry;

const REQUEST_ID_HEADER: &str = "x-request-id";
const DB_MAX_CONNECTIONS: u32 = 32;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub db: Db,
    pub auth: Arc<dyn Authenticate>,
    pub tenants: Arc<TenantRegistry>,
    pub blobs: Arc<dyn BlobStore>,
    pub upload_slots: Arc<Semaphore>,
}

impl AppState {
    pub async fn tenant_id(&self, caller: &Caller) -> AppResult<Uuid> {
        self.tenants.resolve(&self.db, &caller.tenant).await
    }
}

impl FromRequestParts<AppState> for Caller {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        state.auth.authenticate(&parts.headers)
    }
}

pub async fn build_state(config: Config) -> anyhow::Result<AppState> {
    let db = Db::connect(&config.database_url, DB_MAX_CONNECTIONS).await?;
    let auth = build_authenticator(&config.auth).await?;
    let blobs = build_blob_store(&config.blobs, &config.limits)?;
    let upload_slots = Arc::new(Semaphore::new(config.limits.large_upload_concurrency));
    Ok(AppState {
        config: Arc::new(config),
        db,
        auth,
        tenants: Arc::new(TenantRegistry::new()),
        blobs,
        upload_slots,
    })
}

async fn health(State(state): State<AppState>) -> Json<serde_json::Value> {
    let auth_mode = match state.auth.mode() {
        AuthMode::Jwt => "jwt",
        AuthMode::None => "none",
    };
    Json(json!({ "status": "ok", "auth_mode": auth_mode }))
}

/// Reuses an incoming `x-request-id` or makes one; error bodies read it from the task-local.
async fn request_id(request: Request, next: Next) -> Response {
    let id = request
        .headers()
        .get(REQUEST_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let mut response = REQUEST_ID.scope(id.clone(), next.run(request)).await;
    if let Ok(value) = HeaderValue::from_str(&id) {
        response.headers_mut().insert(HeaderName::from_static(REQUEST_ID_HEADER), value);
    }
    response
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .merge(crate::api::routes())
        .layer(middleware::from_fn(request_id))
        .layer(tower_http::trace::TraceLayer::new_for_http())
        .with_state(state)
}

pub async fn serve_on(listener: TcpListener, state: AppState) -> anyhow::Result<()> {
    axum::serve(listener, router(state)).with_graceful_shutdown(shutdown_signal()).await?;
    Ok(())
}

pub async fn serve(config: Config) -> anyhow::Result<()> {
    let listener = TcpListener::bind(config.listen_addr).await?;
    tracing::info!(addr = %config.listen_addr, "mindmount listening");
    serve_on(listener, build_state(config).await?).await
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
```

Add `pub mod api;` and `pub mod app;` to `lib.rs`.

- [ ] **Step 4: Implement the CLI**

`crates/mindmount-cli/src/main.rs`:

```rust
use std::path::PathBuf;

use mindmount_server::auth::dev::{TokenRequest, generate_keypair, mint_token};
use mindmount_server::config::Config;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "mindmount", about = "Multi-tenant file service for agents")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the API server.
    Serve {
        #[arg(long, env = "MINDMOUNT_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Apply database migrations. Use an owner role, not the server's role.
    Migrate {
        #[arg(long, env = "MINDMOUNT_MIGRATE_DATABASE_URL")]
        database_url: String,
    },
    /// Development key pairs.
    Keys {
        #[command(subcommand)]
        command: KeysCommand,
    },
    /// Development tokens.
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
}

#[derive(Subcommand)]
enum KeysCommand {
    /// Write issuer.key (private) and issuer.pub (public) Ed25519 PEM files.
    Generate {
        #[arg(long, default_value = "./dev-keys")]
        out: PathBuf,
    },
}

#[derive(Subcommand)]
enum TokenCommand {
    /// Print a signed JWT.
    Mint {
        #[arg(long)]
        key: PathBuf,
        #[arg(long, default_value = "mindmount-dev")]
        issuer: String,
        #[arg(long, default_value = "mindmount")]
        audience: String,
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        sub: String,
        #[arg(long, value_delimiter = ',')]
        groups: Vec<String>,
        #[arg(long, default_value = "fs:read fs:write")]
        scope: String,
        #[arg(long, value_delimiter = ',')]
        paths: Option<Vec<String>>,
        #[arg(long, default_value_t = 3600)]
        ttl: i64,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).init();
    match Cli::parse().command {
        Command::Serve { config } => mindmount_server::app::serve(Config::load(config.as_deref())?).await,
        Command::Migrate { database_url } => {
            let pool = sqlx::PgPool::connect(&database_url).await?;
            mindmount_server::db::MIGRATOR.run(&pool).await?;
            println!("migrations applied");
            Ok(())
        }
        Command::Keys { command: KeysCommand::Generate { out } } => {
            std::fs::create_dir_all(&out)?;
            let pair = generate_keypair();
            std::fs::write(out.join("issuer.key"), pair.private_pem)?;
            std::fs::write(out.join("issuer.pub"), pair.public_pem)?;
            println!("wrote {0}/issuer.key and {0}/issuer.pub", out.display());
            Ok(())
        }
        Command::Token { command: TokenCommand::Mint { key, issuer, audience, tenant, sub, groups, scope, paths, ttl } } => {
            let request = TokenRequest {
                issuer,
                audience,
                tenant,
                subject: sub,
                groups,
                scope,
                paths,
                expires_at: chrono::Utc::now().timestamp() + ttl,
            };
            println!("{}", mint_token(&std::fs::read_to_string(key)?, &request)?);
            Ok(())
        }
    }
}
```

Also run `cargo add tracing-subscriber --features env-filter` in `crates/mindmount-cli`.

- [ ] **Step 5: Add `TestApp` to the test support**

Append to `tests/common/mod.rs`:

```rust
use mindmount_proto::path::FsPath;
use mindmount_server::app::{AppState, build_state, serve_on};
use mindmount_server::config::{AuthConfig, AuthMode, BlobBackend, BlobConfig, Config, Limits};
use reqwest::Method;
use uuid::Uuid;

pub struct TestApp {
    pub base_url: String,
    pub client: reqwest::Client,
    pub tenant: String,
    pub state: AppState,
}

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
        limits: Limits::default(),
    }
}

impl TestApp {
    pub async fn spawn() -> Self {
        Self::spawn_with(|_| {}).await
    }

    pub async fn spawn_with(customize: impl FnOnce(&mut Config)) -> Self {
        let mut config = test_config();
        customize(&mut config);
        let state = build_state(config).await.expect("state");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(serve_on(listener, state.clone()));
        Self {
            base_url,
            client: reqwest::Client::new(),
            tenant: format!("t-{}", Uuid::new_v4()),
            state,
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    /// Root in this test's tenant (open mode, no identity headers).
    pub fn root(&self) -> Actor<'_> {
        Actor { app: self, principal: None, groups: None, scope: None }
    }

    pub fn user(&self, principal: &str) -> Actor<'_> {
        Actor { app: self, principal: Some(principal.to_owned()), groups: None, scope: None }
    }

    pub async fn tenant_uuid(&self) -> Uuid {
        self.state.tenants.resolve(&self.state.db, &self.tenant).await.unwrap()
    }

    /// Runs SQL as the table owner (bypasses RLS). `$1` is always this test's tenant UUID.
    pub async fn owner_sql(&self, sql: &str) {
        let tenant = self.tenant_uuid().await;
        let pool = sqlx::PgPool::connect(&env().admin_db_url).await.unwrap();
        sqlx::query(sql).bind(tenant).execute(&pool).await.unwrap();
        pool.close().await;
    }

    /// Makes `path` an ACL carrier with `entries` and repoints inheriting descendants,
    /// as Plan 2's `PUT /v1/acl` does. Creates a dir anchor if no node exists at `path`.
    pub async fn make_carrier(&self, path: &str, entries: &[(&str, &str, bool, bool)]) {
        let tenant = self.tenant_uuid().await;
        let pool = sqlx::PgPool::connect(&env().admin_db_url).await.unwrap();
        let fs_path = FsPath::parse(path).unwrap();
        let (lo, hi) = fs_path.descendant_bounds();
        let mut tx = pool.begin().await.unwrap();
        let existing: Option<(Uuid, Uuid)> =
            sqlx::query_as("SELECT id, acl_node_id FROM nodes WHERE tenant_id = $1 AND path = $2")
                .bind(tenant).bind(path).fetch_optional(&mut *tx).await.unwrap();
        let previous_carrier: Uuid = sqlx::query_scalar(
            "SELECT acl_node_id FROM nodes WHERE tenant_id = $1 AND path = ANY($2)
             ORDER BY length(path) DESC LIMIT 1",
        )
        .bind(tenant)
        .bind(fs_path.ancestors_and_self().iter().map(|p| p.as_str().to_owned()).collect::<Vec<_>>())
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        let carrier = match existing {
            Some((id, _)) => {
                sqlx::query("UPDATE nodes SET acl_node_id = id WHERE tenant_id = $1 AND id = $2")
                    .bind(tenant).bind(id).execute(&mut *tx).await.unwrap();
                id
            }
            None => {
                let id = Uuid::new_v4();
                sqlx::query(
                    "INSERT INTO nodes (tenant_id, id, path, kind, acl_node_id, created_by, modified_by)
                     VALUES ($1, $2, $3, 'dir', $2, 'test', 'test')",
                )
                .bind(tenant).bind(id).bind(path).execute(&mut *tx).await.unwrap();
                id
            }
        };
        sqlx::query(
            "UPDATE nodes SET acl_node_id = $2 WHERE tenant_id = $1 AND path > $3 AND path < $4 AND acl_node_id = $5",
        )
        .bind(tenant).bind(carrier).bind(&lo).bind(&hi).bind(previous_carrier)
        .execute(&mut *tx).await.unwrap();
        sqlx::query("DELETE FROM acl_entries WHERE tenant_id = $1 AND acl_node_id = $2")
            .bind(tenant).bind(carrier).execute(&mut *tx).await.unwrap();
        for (principal_type, principal_id, read, write) in entries {
            sqlx::query(
                "INSERT INTO acl_entries (tenant_id, acl_node_id, principal_type, principal_id, can_read, can_write, granted_by)
                 VALUES ($1, $2, $3, $4, $5, $6, 'test')",
            )
            .bind(tenant).bind(carrier).bind(principal_type).bind(principal_id).bind(read).bind(write)
            .execute(&mut *tx).await.unwrap();
        }
        tx.commit().await.unwrap();
        pool.close().await;
    }
}

pub struct Actor<'a> {
    app: &'a TestApp,
    principal: Option<String>,
    groups: Option<String>,
    scope: Option<String>,
}

impl Actor<'_> {
    pub fn groups(mut self, groups: &str) -> Self {
        self.groups = Some(groups.to_owned());
        self
    }

    pub fn scope(mut self, scope: &str) -> Self {
        self.scope = Some(scope.to_owned());
        self
    }

    pub fn request(&self, method: Method, url_path: &str) -> reqwest::RequestBuilder {
        let mut builder = self.app.client.request(method, self.app.url(url_path))
            .header("x-mindmount-tenant", &self.app.tenant);
        if let Some(principal) = &self.principal {
            builder = builder.header("x-mindmount-principal", principal);
        }
        if let Some(groups) = &self.groups {
            builder = builder.header("x-mindmount-groups", groups);
        }
        if let Some(scope) = &self.scope {
            builder = builder.header("x-mindmount-scope", scope);
        }
        builder
    }

    pub fn file_url(fs_path: &str) -> String {
        format!("/v1/files/{}", FsPath::parse(fs_path).unwrap().to_url_tail())
    }

    pub async fn put_text(&self, fs_path: &str, body: &str) -> reqwest::Response {
        self.request(Method::PUT, &Self::file_url(fs_path))
            .header("content-type", "text/markdown")
            .body(body.to_owned())
            .send()
            .await
            .unwrap()
    }

    pub async fn get_file(&self, fs_path: &str) -> reqwest::Response {
        self.request(Method::GET, &Self::file_url(fs_path)).send().await.unwrap()
    }

    pub async fn delete_file(&self, fs_path: &str) -> reqwest::Response {
        self.request(Method::DELETE, &Self::file_url(fs_path)).send().await.unwrap()
    }
}
```

Add the dev-dependency `mindmount-proto`: run `cargo add --dev mindmount-proto --path ../mindmount-proto` from `crates/mindmount-server`.

- [ ] **Step 6: Run the tests**

Run: `cargo test -p mindmount-server --test health`
Expected: `health_reports_auth_mode_and_request_id` passes; `errors_carry_the_request_id` is ignored.

Run: `cargo build -p mindmount-cli && ./target/debug/mindmount keys generate --out /tmp/mindmount-keys && ./target/debug/mindmount token mint --key /tmp/mindmount-keys/issuer.key --tenant demo --sub alice`
Expected: a JWT printed on one line (three dot-separated parts).

- [ ] **Step 7: Add the Dockerfile and the compose service**

`apps/mindmount/Dockerfile`:

```dockerfile
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release -p mindmount-cli

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/mindmount /usr/local/bin/mindmount
EXPOSE 7070
ENTRYPOINT ["mindmount"]
CMD ["serve"]
```

Append this to `docker-compose.yml` under `services:`:

```yaml
  migrate:
    build: .
    command: ["migrate"]
    environment:
      MINDMOUNT_MIGRATE_DATABASE_URL: postgres://postgres:postgres@postgres:5432/mindmount
    depends_on:
      postgres: { condition: service_healthy }

  mindmount:
    build: .
    environment:
      MINDMOUNT_AUTH_MODE: none
      # Dev only: the compose stack connects as the owner. Production uses a non-owner
      # login role that is a member of mindmount_app, so row-level security applies.
      MINDMOUNT_DATABASE_URL: postgres://postgres:postgres@postgres:5432/mindmount
      MINDMOUNT_BLOBS__BACKEND: s3
      MINDMOUNT_BLOBS__BUCKET: mindmount
      MINDMOUNT_BLOBS__ENDPOINT: http://s3:9090
      MINDMOUNT_BLOBS__FORCE_PATH_STYLE: "true"
      AWS_ACCESS_KEY_ID: dev
      AWS_SECRET_ACCESS_KEY: dev
      AWS_REGION: us-east-1
    ports: ["7070:7070"]
    depends_on:
      migrate: { condition: service_completed_successfully }
      s3: { condition: service_started }
```

The compose stack connects as `postgres`, a superuser that bypasses row-level security. The
README (Plan 3) documents the production role setup. Tests always use the non-owner role.

- [ ] **Step 8: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): app skeleton, health, CLI (serve/migrate/keys/token), test harness

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 9: Node rows, path locks, and the resolver

**Files:**
- Create: `crates/mindmount-server/src/store/mod.rs`, `store/node.rs`, `store/locks.rs`, `store/resolver.rs`
- Modify: `crates/mindmount-server/src/lib.rs` (add `pub mod store;`)
- Create: `crates/mindmount-server/tests/resolver.rs`

**Interfaces:**
- Consumes: `FsPath`, `NodeKind`, `EntryMeta`, `etag`, `AppError`.
- Produces:
  - `store::node::{NodeRow, NODE_COLUMNS, NODE_FROM}`
    - `NodeRow` fields: `id`, `path: String`, `kind: String`, `target_id`, `target_path: Option<String>`, `traverse`, `acl_node_id`, `external_key`, `blob_sha256: Option<Vec<u8>>`, `content_sha256: Option<Vec<u8>>`, `size_bytes: Option<i64>`, `media_type`, `version: i64`, `snapshots: Option<bool>`, `metadata: serde_json::Value`, `created_by`, `modified_by`, `created_at`, `modified_at`
    - Methods: `kind() -> NodeKind`, `fs_path() -> FsPath`, `is_carrier() -> bool`, `to_entry(&self, shown_path: &FsPath, can_write: bool) -> EntryMeta`
  - `store::locks::lock_paths(conn: &mut PgConnection, tenant: Uuid, exclusive: &[FsPath], shared: &[FsPath]) -> AppResult<()>`
  - `store::resolver::{resolve, Resolved, TraversedLink, FollowFinal}`
    - `resolve(conn: &mut PgConnection, tenant: Uuid, requested: &FsPath, follow_final: FollowFinal, max_hops: u8) -> AppResult<Resolved>`
    - A file ancestor fails with `not_a_directory(..).obstructed_by(file.acl_node_id)`, so the error is concealed from callers who cannot read that file (Task 13).
    - `Resolved` fields: `requested: FsPath`, `physical: FsPath`, `node: Option<NodeRow>`, `carrier_id: Uuid`, `snapshots: bool`, `traversed_links: Vec<TraversedLink>`
    - `TraversedLink { link_path: FsPath, link_carrier: Uuid }`
    - `FollowFinal::{Yes, No}`: whether a link at the requested path itself is followed

- [ ] **Step 1: Add the dependency**

```bash
cd crates/mindmount-server && cargo add hex && cd ../..
```

- [ ] **Step 2: Write the failing resolver tests**

`tests/resolver.rs`:

```rust
mod common;

use mindmount_proto::error::ErrorCode;
use mindmount_proto::path::FsPath;
use mindmount_server::store::resolver::{FollowFinal, resolve};
use common::TestApp;
use uuid::Uuid;

const HOPS: u8 = 8;

fn p(raw: &str) -> FsPath {
    FsPath::parse(raw).unwrap()
}

async fn add_dir(app: &TestApp, path: &str) {
    app.owner_sql(&format!(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, created_by, modified_by)
         SELECT $1, '{path}', 'dir', acl_node_id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'"
    ))
    .await;
}

async fn add_file(app: &TestApp, path: &str) {
    app.owner_sql(&format!(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, content, content_sha256, size_bytes, created_by, modified_by)
         SELECT $1, '{path}', 'file', acl_node_id, 'x', '\\x00', 1, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'"
    ))
    .await;
}

async fn add_link(app: &TestApp, path: &str, target: &str) {
    app.owner_sql(&format!(
        "INSERT INTO nodes (tenant_id, path, kind, target_id, traverse, acl_node_id, created_by, modified_by)
         SELECT $1, '{path}', 'link', (SELECT id FROM nodes WHERE tenant_id = $1 AND path = '{target}'), true,
                acl_node_id, 't', 't'
         FROM nodes WHERE tenant_id = $1 AND path = '/'"
    ))
    .await;
}

async fn node_id(app: &TestApp, path: &str) -> Uuid {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar("SELECT id FROM nodes WHERE path = $1").bind(path).fetch_one(&mut *tx).await.unwrap()
}

#[tokio::test]
async fn plain_path_resolves_to_itself_with_root_carrier() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_uuid().await;
    let root = node_id(&app, "/").await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let resolved = resolve(&mut tx, tenant, &p("/a/b.md"), FollowFinal::Yes, HOPS).await.unwrap();
    assert_eq!(resolved.physical, p("/a/b.md"));
    assert!(resolved.node.is_none());
    assert_eq!(resolved.carrier_id, root);
    assert!(!resolved.snapshots);
    assert!(resolved.traversed_links.is_empty());
}

#[tokio::test]
async fn file_ancestor_is_not_a_directory() {
    let app = TestApp::spawn().await;
    add_file(&app, "/a.md").await;
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let error = resolve(&mut tx, tenant, &p("/a.md/x"), FollowFinal::Yes, HOPS).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::NotADirectory);
    assert_eq!(error.obstruction_carrier, Some(node_id(&app, "/").await), "the file's carrier travels with the error");
}

#[tokio::test]
async fn folder_link_rewrites_to_the_target() {
    let app = TestApp::spawn().await;
    add_dir(&app, "/conv/c1").await;
    add_link(&app, "/personal/alice/c1", "/conv/c1").await;
    add_file(&app, "/conv/c1/notes.md").await;
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let resolved = resolve(&mut tx, tenant, &p("/personal/alice/c1/notes.md"), FollowFinal::Yes, HOPS)
        .await
        .unwrap();
    assert_eq!(resolved.physical, p("/conv/c1/notes.md"));
    assert_eq!(resolved.node.unwrap().path, "/conv/c1/notes.md");
    assert_eq!(resolved.traversed_links.len(), 1);
    assert_eq!(resolved.traversed_links[0].link_path, p("/personal/alice/c1"));
}

#[tokio::test]
async fn final_link_is_returned_when_not_followed() {
    let app = TestApp::spawn().await;
    add_dir(&app, "/conv/c1").await;
    add_link(&app, "/l", "/conv/c1").await;
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let resolved = resolve(&mut tx, tenant, &p("/l"), FollowFinal::No, HOPS).await.unwrap();
    assert_eq!(resolved.node.unwrap().kind, "link");
    let followed = resolve(&mut tx, tenant, &p("/l"), FollowFinal::Yes, HOPS).await.unwrap();
    assert_eq!(followed.physical, p("/conv/c1"));
}

#[tokio::test]
async fn self_referencing_link_is_a_loop() {
    let app = TestApp::spawn().await;
    add_dir(&app, "/loop").await;
    app.owner_sql(
        "UPDATE nodes SET kind = 'link', traverse = true, target_id = id WHERE tenant_id = $1 AND path = '/loop'",
    )
    .await;
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let error = resolve(&mut tx, tenant, &p("/loop/x"), FollowFinal::Yes, HOPS).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::LinkLoop);
}

#[tokio::test]
async fn nearest_carrier_and_snapshot_policy_win() {
    let app = TestApp::spawn().await;
    app.make_carrier("/team", &[("group", "team_a", true, true)]).await;
    let team = node_id(&app, "/team").await;
    app.owner_sql("UPDATE nodes SET snapshots = true WHERE tenant_id = $1 AND path = '/team'").await;
    add_dir(&app, "/team/raw").await;
    app.owner_sql("UPDATE nodes SET snapshots = false WHERE tenant_id = $1 AND path = '/team/raw'").await;

    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let inside = resolve(&mut tx, tenant, &p("/team/x/y.md"), FollowFinal::Yes, HOPS).await.unwrap();
    assert_eq!(inside.carrier_id, team);
    assert!(inside.snapshots);
    let raw = resolve(&mut tx, tenant, &p("/team/raw/z.md"), FollowFinal::Yes, HOPS).await.unwrap();
    assert!(!raw.snapshots);
}
```

`add_dir` gives `/team/raw` the root carrier, not `/team`'s. That's acceptable in the
fixture: the snapshot test checks policy only. The carrier test uses `/team/x/y.md`, which
has no row of its own, so it inherits from the `/team` anchor.

- [ ] **Step 3: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test resolver`
Expected: compile errors (`store` module missing).

- [ ] **Step 4: Implement `store/node.rs`**

```rust
use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, NodeKind, etag};
use chrono::{DateTime, Utc};
use uuid::Uuid;

/// Every node column except `content`, plus the link target's path. Content is fetched only
/// when a file body is actually read.
pub const NODE_COLUMNS: &str = "n.id, n.path, n.kind, n.target_id, t.path AS target_path, n.traverse, \
     n.acl_node_id, n.external_key, n.blob_sha256, n.content_sha256, n.size_bytes, n.media_type, \
     n.version, n.snapshots, n.metadata, n.created_by, n.modified_by, n.created_at, n.modified_at";

pub const NODE_FROM: &str = "nodes n LEFT JOIN nodes t ON t.tenant_id = n.tenant_id AND t.id = n.target_id";

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct NodeRow {
    pub id: Uuid,
    pub path: String,
    pub kind: String,
    pub target_id: Option<Uuid>,
    pub target_path: Option<String>,
    pub traverse: Option<bool>,
    pub acl_node_id: Uuid,
    pub external_key: Option<String>,
    pub blob_sha256: Option<Vec<u8>>,
    pub content_sha256: Option<Vec<u8>>,
    pub size_bytes: Option<i64>,
    pub media_type: Option<String>,
    pub version: i64,
    pub snapshots: Option<bool>,
    pub metadata: serde_json::Value,
    pub created_by: String,
    pub modified_by: String,
    pub created_at: DateTime<Utc>,
    pub modified_at: DateTime<Utc>,
}

impl NodeRow {
    pub fn kind(&self) -> NodeKind {
        match self.kind.as_str() {
            "file" => NodeKind::File,
            "link" => NodeKind::Link,
            _ => NodeKind::Dir,
        }
    }

    pub fn fs_path(&self) -> FsPath {
        FsPath::parse(&self.path).expect("stored paths are valid")
    }

    pub fn is_carrier(&self) -> bool {
        self.acl_node_id == self.id
    }

    /// `shown_path` is the path the caller asked for (virtual when reached through a link).
    pub fn to_entry(&self, shown_path: &FsPath, can_write: bool) -> EntryMeta {
        EntryMeta {
            path: shown_path.clone(),
            name: shown_path.name().to_owned(),
            kind: self.kind(),
            implicit: false,
            node_id: Some(self.id),
            size_bytes: self.size_bytes,
            media_type: self.media_type.clone(),
            version: Some(self.version),
            etag: Some(etag(self.id, self.version)),
            content_sha256: self.content_sha256.as_deref().map(hex::encode),
            created_at: Some(self.created_at),
            created_by: Some(self.created_by.clone()),
            modified_at: Some(self.modified_at),
            modified_by: Some(self.modified_by.clone()),
            can_write,
            acl_id: Some(self.acl_node_id),
            link_target: self.target_path.as_deref().and_then(|p| FsPath::parse(p).ok()),
            traverse: self.traverse,
            metadata: Some(self.metadata.clone()),
        }
    }
}
```

- [ ] **Step 5: Implement `store/locks.rs`**

```rust
use std::collections::BTreeMap;

use mindmount_proto::path::FsPath;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::AppResult;

/// Takes transaction-scoped advisory locks in path order (ancestors before descendants),
/// so every writer acquires locks in one global order and cannot deadlock.
/// A path requested both ways is locked exclusively.
pub async fn lock_paths(
    conn: &mut PgConnection,
    tenant: Uuid,
    exclusive: &[FsPath],
    shared: &[FsPath],
) -> AppResult<()> {
    let mut wanted: BTreeMap<&str, bool> = BTreeMap::new();
    for path in shared {
        wanted.entry(path.as_str()).or_insert(false);
    }
    for path in exclusive {
        wanted.insert(path.as_str(), true);
    }
    for (path, is_exclusive) in wanted {
        let sql = if is_exclusive {
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))"
        } else {
            "SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))"
        };
        sqlx::query(sql).bind(format!("{tenant}:{path}")).execute(&mut *conn).await?;
    }
    Ok(())
}
```

- [ ] **Step 6: Implement `store/resolver.rs`**

```rust
use std::collections::HashMap;

use mindmount_proto::path::FsPath;
use sqlx::PgConnection;
use uuid::Uuid;

use super::node::{NODE_COLUMNS, NODE_FROM, NodeRow};
use crate::error::{AppError, AppResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowFinal {
    Yes,
    No,
}

#[derive(Debug, Clone)]
pub struct TraversedLink {
    pub link_path: FsPath,
    pub link_carrier: Uuid,
}

#[derive(Debug, Clone)]
pub struct Resolved {
    pub requested: FsPath,
    pub physical: FsPath,
    pub node: Option<NodeRow>,
    pub carrier_id: Uuid,
    pub snapshots: bool,
    pub traversed_links: Vec<TraversedLink>,
}

async fn chain_rows(conn: &mut PgConnection, tenant: Uuid, path: &FsPath) -> AppResult<HashMap<String, NodeRow>> {
    let chain: Vec<String> = path.ancestors_and_self().iter().map(|p| p.as_str().to_owned()).collect();
    let rows: Vec<NodeRow> = sqlx::query_as(&format!(
        "SELECT {NODE_COLUMNS} FROM {NODE_FROM} WHERE n.tenant_id = $1 AND n.path = ANY($2)"
    ))
    .bind(tenant)
    .bind(&chain)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().map(|row| (row.path.clone(), row)).collect())
}

/// One query per hop: load every ancestor row, follow the first link on the way down,
/// reject file ancestors, and pick the nearest carrier and snapshot policy.
pub async fn resolve(
    conn: &mut PgConnection,
    tenant: Uuid,
    requested: &FsPath,
    follow_final: FollowFinal,
    max_hops: u8,
) -> AppResult<Resolved> {
    let mut physical = requested.clone();
    let mut traversed_links = Vec::new();

    'hop: for _ in 0..=max_hops {
        let rows = chain_rows(conn, tenant, &physical).await?;
        let chain = physical.ancestors_and_self();
        let last = chain.len() - 1;

        for (depth, step) in chain.iter().enumerate() {
            let Some(row) = rows.get(step.as_str()) else { continue };
            let is_final = depth == last;
            match row.kind.as_str() {
                "file" if !is_final => {
                    return Err(AppError::not_a_directory(requested).obstructed_by(row.acl_node_id));
                }
                "link" if !is_final || follow_final == FollowFinal::Yes => {
                    let target = row
                        .target_path
                        .as_deref()
                        .and_then(|t| FsPath::parse(t).ok())
                        .ok_or_else(|| AppError::not_found(requested))?;
                    traversed_links.push(TraversedLink { link_path: step.clone(), link_carrier: row.acl_node_id });
                    physical = physical.rebase(step, &target);
                    continue 'hop;
                }
                _ => {}
            }
        }

        let deepest = chain
            .iter()
            .rev()
            .find_map(|step| rows.get(step.as_str()))
            .ok_or_else(|| AppError::internal("tenant has no root anchor"))?;
        let snapshots = chain
            .iter()
            .rev()
            .filter_map(|step| rows.get(step.as_str()))
            .find(|row| row.kind == "dir" && row.snapshots.is_some())
            .and_then(|row| row.snapshots)
            .unwrap_or(false);
        return Ok(Resolved {
            requested: requested.clone(),
            carrier_id: deepest.acl_node_id,
            snapshots,
            node: rows.get(physical.as_str()).cloned(),
            physical,
            traversed_links,
        });
    }
    Err(AppError::link_loop(requested))
}
```

`src/store/mod.rs`:

```rust
pub mod locks;
pub mod node;
pub mod resolver;
```

- [ ] **Step 7: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test resolver`
Expected: 6 tests pass.

- [ ] **Step 8: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): node rows, advisory path locks, link-aware resolver

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 10: Access checks

**Files:**
- Create: `crates/mindmount-server/src/store/access.rs`
- Modify: `crates/mindmount-server/src/store/mod.rs` (add `pub mod access;`)
- Create: `crates/mindmount-server/tests/access.rs`

**Interfaces:**
- Consumes: `Caller`, `Resolved`, `FsPath`.
- Produces:
  - `store::access::{Need, Perm, carrier_perm, check, check_traversed_links, paths_allow, readable_carrier_ids}`
  - `Need::{Read, Write}`; `Perm { read: bool, write: bool }`
  - `carrier_perm(conn, tenant, caller, carrier: Uuid) -> AppResult<Perm>`: the ACL intersected with scopes. Admin and root get everything.
  - `paths_allow(caller, paths: &[&FsPath]) -> bool`: every path must sit inside some allowed prefix.
  - `check_traversed_links(conn, tenant, caller, resolved: &Resolved) -> AppResult<()>`: `not_found` when any link on the way is unreadable. `check` calls it. So does every folder or search fallback that grants access through readable descendants, and it runs **before** the fallback.
  - `check(conn, tenant, caller, resolved: &Resolved, need: Need) -> AppResult<Perm>`:
    - outside `paths` gives `forbidden`;
    - an unreadable traversed link or carrier gives `not_found`;
    - a readable but unwritable carrier, when writing, gives `forbidden`.
  - `readable_carrier_ids(conn, tenant, caller) -> AppResult<Option<Vec<Uuid>>>`: `None` means no ACL filter (admin or root).

- [ ] **Step 1: Write the failing tests**

`tests/access.rs`:

```rust
mod common;

use mindmount_proto::error::ErrorCode;
use mindmount_proto::path::FsPath;
use mindmount_server::auth::{Caller, Scopes};
use mindmount_server::store::access::{Need, check, readable_carrier_ids};
use mindmount_server::store::resolver::{FollowFinal, resolve};
use common::TestApp;

fn caller(app: &TestApp, principal: &str, groups: &[&str], scope: &str) -> Caller {
    Caller {
        tenant: app.tenant.clone(),
        principal: principal.into(),
        groups: groups.iter().map(|g| g.to_string()).collect(),
        scopes: Scopes::parse(scope),
        paths: None,
        root: false,
    }
}

async fn check_path(app: &TestApp, who: &Caller, path: &str, need: Need) -> Result<(), ErrorCode> {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let resolved = resolve(&mut tx, tenant, &FsPath::parse(path).unwrap(), FollowFinal::Yes, 8).await.unwrap();
    check(&mut tx, tenant, who, &resolved, need).await.map(|_| ()).map_err(|e| e.code)
}

const RW: &str = "fs:read fs:write";

#[tokio::test]
async fn default_root_acl_lets_tenant_members_read_and_write() {
    let app = TestApp::spawn().await;
    let alice = caller(&app, "alice", &[], RW);
    assert_eq!(check_path(&app, &alice, "/notes/a.md", Need::Write).await, Ok(()));
}

#[tokio::test]
async fn explicit_carrier_replaces_inherited_entries() {
    let app = TestApp::spawn().await;
    app.make_carrier("/private", &[("user", "bob", true, true)]).await;
    let alice = caller(&app, "alice", &[], RW);
    let bob = caller(&app, "bob", &[], RW);
    assert_eq!(check_path(&app, &alice, "/private/x.md", Need::Read).await, Err(ErrorCode::NotFound));
    assert_eq!(check_path(&app, &bob, "/private/x.md", Need::Write).await, Ok(()));
}

#[tokio::test]
async fn group_read_only_grant_forbids_writes() {
    let app = TestApp::spawn().await;
    app.make_carrier("/team", &[("group", "team_a", true, false)]).await;
    let carol = caller(&app, "carol", &["team_a"], RW);
    assert_eq!(check_path(&app, &carol, "/team/x.md", Need::Read).await, Ok(()));
    assert_eq!(check_path(&app, &carol, "/team/x.md", Need::Write).await, Err(ErrorCode::Forbidden));
}

#[tokio::test]
async fn carrier_without_entries_is_admin_only() {
    let app = TestApp::spawn().await;
    app.make_carrier("/system", &[]).await;
    let alice = caller(&app, "alice", &[], RW);
    let admin = caller(&app, "ops", &[], "fs:admin");
    assert_eq!(check_path(&app, &alice, "/system/x", Need::Read).await, Err(ErrorCode::NotFound));
    assert_eq!(check_path(&app, &admin, "/system/x", Need::Write).await, Ok(()));
}

#[tokio::test]
async fn scopes_cap_the_acl() {
    let app = TestApp::spawn().await;
    let reader = caller(&app, "alice", &[], "fs:read");
    assert_eq!(check_path(&app, &reader, "/a.md", Need::Write).await, Err(ErrorCode::Forbidden));
}

#[tokio::test]
async fn paths_restriction_applies_to_admins_too() {
    let app = TestApp::spawn().await;
    let mut admin = caller(&app, "ops", &[], "fs:admin");
    admin.paths = Some(vec![FsPath::parse("/conv/c1").unwrap()]);
    assert_eq!(check_path(&app, &admin, "/conv/c1/x.md", Need::Write).await, Ok(()));
    assert_eq!(check_path(&app, &admin, "/conv/c2/x.md", Need::Read).await, Err(ErrorCode::Forbidden));
}

#[tokio::test]
async fn unreadable_link_hides_a_readable_target() {
    let app = TestApp::spawn().await;
    app.make_carrier("/private", &[("user", "bob", true, true)]).await;
    app.owner_sql(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, created_by, modified_by)
         SELECT $1, '/shared', 'dir', acl_node_id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'",
    )
    .await;
    app.owner_sql(
        "INSERT INTO nodes (tenant_id, path, kind, target_id, traverse, acl_node_id, created_by, modified_by)
         SELECT $1, '/private/alias', 'link', s.id, true, p.id, 't', 't'
         FROM nodes s, nodes p
         WHERE s.tenant_id = $1 AND s.path = '/shared' AND p.tenant_id = $1 AND p.path = '/private'",
    )
    .await;
    let alice = caller(&app, "alice", &[], RW);
    assert_eq!(check_path(&app, &alice, "/shared/doc.md", Need::Read).await, Ok(()));
    assert_eq!(check_path(&app, &alice, "/private/alias/doc.md", Need::Read).await, Err(ErrorCode::NotFound));
}

#[tokio::test]
async fn readable_ids_list_root_and_group_carriers() {
    let app = TestApp::spawn().await;
    app.make_carrier("/team", &[("group", "team_a", true, false)]).await;
    app.make_carrier("/other", &[("user", "zed", true, true)]).await;
    let tenant = app.tenant_uuid().await;
    let carol = caller(&app, "carol", &["team_a"], RW);
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let ids = readable_carrier_ids(&mut tx, tenant, &carol).await.unwrap().unwrap();
    assert_eq!(ids.len(), 2, "root (tenant:*) and /team");
    let admin = caller(&app, "ops", &[], "fs:admin");
    assert!(readable_carrier_ids(&mut tx, tenant, &admin).await.unwrap().is_none());
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test access`
Expected: compile errors (`store::access` missing).

- [ ] **Step 3: Implement `store/access.rs`**

```rust
use mindmount_proto::path::FsPath;
use sqlx::PgConnection;
use uuid::Uuid;

use super::resolver::Resolved;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    Read,
    Write,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Perm {
    pub read: bool,
    pub write: bool,
}

/// Entries that apply to the caller: their user, any of their groups, or the whole tenant.
fn principal_match(user_param: usize, groups_param: usize) -> String {
    format!(
        "((principal_type = 'user' AND principal_id = ${user_param}) \
         OR (principal_type = 'group' AND principal_id = ANY(${groups_param})) \
         OR (principal_type = 'tenant' AND principal_id = '*'))"
    )
}

/// ACL entries on one carrier, combined across matching principals, capped by token scopes.
pub async fn carrier_perm(conn: &mut PgConnection, tenant: Uuid, caller: &Caller, carrier: Uuid) -> AppResult<Perm> {
    if caller.bypasses_acl() {
        return Ok(Perm { read: true, write: true });
    }
    let (read, write): (bool, bool) = sqlx::query_as(&format!(
        "SELECT coalesce(bool_or(can_read), false), coalesce(bool_or(can_write), false)
         FROM acl_entries WHERE tenant_id = $1 AND acl_node_id = $2 AND {}",
        principal_match(3, 4)
    ))
    .bind(tenant)
    .bind(carrier)
    .bind(&caller.principal)
    .bind(&caller.groups)
    .fetch_one(&mut *conn)
    .await?;
    Ok(Perm { read: read && caller.scopes.read, write: write && caller.scopes.write })
}

pub fn paths_allow(caller: &Caller, paths: &[&FsPath]) -> bool {
    let Some(allowed) = &caller.paths else { return true };
    paths.iter().all(|path| allowed.iter().any(|prefix| path.is_same_or_descendant_of(prefix)))
}

pub async fn check(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: &Resolved,
    need: Need,
) -> AppResult<Perm> {
    if !paths_allow(caller, &[&resolved.requested, &resolved.physical]) {
        return Err(AppError::forbidden("path is outside the token's allowed paths"));
    }
    check_traversed_links(conn, tenant, caller, resolved).await?;
    let perm = carrier_perm(conn, tenant, caller, resolved.carrier_id).await?;
    if !perm.read {
        return Err(AppError::not_found(&resolved.requested));
    }
    if need == Need::Write && !perm.write {
        return Err(AppError::forbidden("no write access"));
    }
    Ok(perm)
}

/// A path reached through a link the caller cannot read does not exist for them, even when
/// the target's content is readable on its own path.
pub async fn check_traversed_links(conn: &mut PgConnection, tenant: Uuid, caller: &Caller, resolved: &Resolved) -> AppResult<()> {
    for link in &resolved.traversed_links {
        if !carrier_perm(conn, tenant, caller, link.link_carrier).await?.read {
            return Err(AppError::not_found(&resolved.requested));
        }
    }
    Ok(())
}

/// Carriers the caller may read, for `acl_node_id = ANY(..)` filters. `None` means no filter.
pub async fn readable_carrier_ids(conn: &mut PgConnection, tenant: Uuid, caller: &Caller) -> AppResult<Option<Vec<Uuid>>> {
    if caller.bypasses_acl() {
        return Ok(None);
    }
    if !caller.scopes.read {
        return Ok(Some(Vec::new()));
    }
    let ids: Vec<Uuid> = sqlx::query_scalar(&format!(
        "SELECT DISTINCT acl_node_id FROM acl_entries WHERE tenant_id = $1 AND can_read AND {}",
        principal_match(2, 3)
    ))
    .bind(tenant)
    .bind(&caller.principal)
    .bind(&caller.groups)
    .fetch_all(&mut *conn)
    .await?;
    Ok(Some(ids))
}
```

Add `pub mod access;` to `src/store/mod.rs`.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test access`
Expected: 8 tests pass.

- [ ] **Step 5: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): ACL access checks with scopes and path restrictions

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 11: Streaming ingest (inline or blob, hashed while streaming)

**Files:**
- Create: `crates/mindmount-server/src/ingest.rs`
- Modify: `crates/mindmount-server/src/lib.rs` (add `pub mod ingest;`)
- Create: `crates/mindmount-server/tests/ingest.rs`

**Interfaces:**
- Consumes: `BlobStore`, `BlobUpload`, `BlobKey`, `AppError`.
- Produces:
  - `ingest::{Stored, Ingested, IngestLimits, ingest}`
  - `Stored::{Inline(String), Blob(BlobKey)}`
  - `Ingested { stored: Stored, sha256: [u8; 32], size: u64 }`. Content is inline only when it fits `inline_max`, is UTF-8, and has no NUL byte (PostgreSQL `TEXT` cannot hold NUL); everything else is a blob.
  - `IngestLimits { inline_max: usize, max_file_bytes: u64, key_prefix: String }`
  - `ingest<S, E>(body: S, blobs: &dyn BlobStore, tenant: Uuid, limits: &IngestLimits, expected_sha256: Option<[u8; 32]>, upload_slots: &Semaphore) -> AppResult<Ingested>`, where `S: Stream<Item = Result<Bytes, E>> + Unpin` and `E: Display`

Memory per upload is bounded. At most `inline_max` bytes are buffered before the
inline-or-blob decision. After that only the S3 part buffers are held (Task 5): one part
being filled plus `upload_parts_in_flight - 1` parts in flight. A permit from
`upload_slots` is held for the whole blob upload.

- [ ] **Step 1: Add the dependency**

```bash
cd crates/mindmount-server && cargo add sha2 && cd ../..
```

- [ ] **Step 2: Write the failing tests**

`tests/ingest.rs`:

```rust
mod common;

use mindmount_proto::error::ErrorCode;
use mindmount_server::blobs::build_blob_store;
use mindmount_server::ingest::{IngestLimits, Stored, ingest};
use bytes::Bytes;
use futures::TryStreamExt;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use uuid::Uuid;

fn limits(inline_max: usize, max_file_bytes: u64) -> IngestLimits {
    IngestLimits { inline_max, max_file_bytes, key_prefix: "ingest-test".into() }
}

fn chunks(data: &[u8], size: usize) -> impl futures::Stream<Item = Result<Bytes, std::io::Error>> + Unpin {
    futures::stream::iter(data.chunks(size).map(|c| Ok(Bytes::copy_from_slice(c))).collect::<Vec<_>>())
}

fn sha(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

#[tokio::test]
async fn small_text_is_inline_and_hashed() {
    let blobs = build_blob_store(&common::test_config().blobs, &Default::default()).unwrap();
    let slots = Semaphore::new(1);
    let data = "hello ünïcode".as_bytes();
    let result = ingest(chunks(data, 3), blobs.as_ref(), Uuid::new_v4(), &limits(1024, 1 << 20), None, &slots)
        .await
        .unwrap();
    assert!(matches!(result.stored, Stored::Inline(ref text) if text == "hello ünïcode"));
    assert_eq!(result.sha256, sha(data));
    assert_eq!(result.size, data.len() as u64);
}

#[tokio::test]
async fn binary_and_large_text_become_blobs() {
    let blobs = build_blob_store(&common::test_config().blobs, &Default::default()).unwrap();
    let slots = Semaphore::new(1);

    let binary = [0xff_u8, 0xfe, 0x00, 0x01];
    let result = ingest(chunks(&binary, 2), blobs.as_ref(), Uuid::new_v4(), &limits(1024, 1 << 20), None, &slots)
        .await
        .unwrap();
    assert!(matches!(result.stored, Stored::Blob(_)));

    let large = "a".repeat(5000);
    let result = ingest(chunks(large.as_bytes(), 700), blobs.as_ref(), Uuid::new_v4(), &limits(1024, 1 << 20), None, &slots)
        .await
        .unwrap();
    let Stored::Blob(key) = result.stored else { panic!("expected blob") };
    let stored: Vec<u8> = blobs.get(&key, None).await.unwrap().map_ok(|b| b.to_vec()).try_concat().await.unwrap();
    assert_eq!(stored, large.as_bytes());
    assert_eq!(result.sha256, sha(large.as_bytes()));
}

#[tokio::test]
async fn utf8_with_nul_becomes_a_blob() {
    let blobs = build_blob_store(&common::test_config().blobs, &Default::default()).unwrap();
    let slots = Semaphore::new(1);
    let data = b"a\0b";
    let result = ingest(chunks(data, 3), blobs.as_ref(), Uuid::new_v4(), &limits(1024, 1 << 20), None, &slots)
        .await
        .unwrap();
    let Stored::Blob(key) = result.stored else { panic!("NUL cannot be stored in TEXT") };
    let stored: Vec<u8> = blobs.get(&key, None).await.unwrap().map_ok(|b| b.to_vec()).try_concat().await.unwrap();
    assert_eq!(stored, data);
}

#[tokio::test]
async fn oversized_upload_is_rejected_while_streaming() {
    let blobs = build_blob_store(&common::test_config().blobs, &Default::default()).unwrap();
    let slots = Semaphore::new(1);
    let data = vec![b'x'; 10_000];
    let error = ingest(chunks(&data, 1000), blobs.as_ref(), Uuid::new_v4(), &limits(100, 5_000), None, &slots)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::TooLarge);
}

#[tokio::test]
async fn digest_mismatch_is_rejected() {
    let blobs = build_blob_store(&common::test_config().blobs, &Default::default()).unwrap();
    let slots = Semaphore::new(1);
    let error = ingest(chunks(b"abc", 3), blobs.as_ref(), Uuid::new_v4(), &limits(1024, 1 << 20), Some([0; 32]), &slots)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
}

#[tokio::test]
async fn interrupted_stream_fails() {
    let blobs = build_blob_store(&common::test_config().blobs, &Default::default()).unwrap();
    let slots = Semaphore::new(1);
    let body = futures::stream::iter(vec![
        Ok(Bytes::from(vec![b'x'; 2000])),
        Err(std::io::Error::other("connection reset")),
    ]);
    let error = ingest(body, blobs.as_ref(), Uuid::new_v4(), &limits(100, 1 << 20), None, &slots).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
}
```

`test_config()` calls `env()`, which sets the AWS variables before the store is built.

- [ ] **Step 3: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test ingest`
Expected: compile errors (`ingest` module missing).

- [ ] **Step 4: Implement `ingest.rs`**

```rust
use std::fmt::Display;

use bytes::Bytes;
use futures::{Stream, StreamExt};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::blobs::{BlobKey, BlobStore, BlobUpload};
use crate::error::{AppError, AppResult};

pub enum Stored {
    Inline(String),
    Blob(BlobKey),
}

pub struct Ingested {
    pub stored: Stored,
    pub sha256: [u8; 32],
    pub size: u64,
}

pub struct IngestLimits {
    pub inline_max: usize,
    pub max_file_bytes: u64,
    pub key_prefix: String,
}

struct Progress {
    hasher: Sha256,
    size: u64,
    max_file_bytes: u64,
}

impl Progress {
    fn absorb(&mut self, chunk: &[u8]) -> AppResult<()> {
        self.size += chunk.len() as u64;
        if self.size > self.max_file_bytes {
            return Err(AppError::too_large(format!("file exceeds {} bytes", self.max_file_bytes)));
        }
        self.hasher.update(chunk);
        Ok(())
    }
}

/// Valid UTF-8, but PostgreSQL `TEXT` cannot store it, so such content goes to a blob.
const NUL: u8 = 0;

fn interrupted(error: impl Display) -> AppError {
    AppError::invalid_request(format!("upload interrupted: {error}"))
}

fn verify_digest(actual: &[u8; 32], expected: Option<[u8; 32]>) -> AppResult<()> {
    match expected {
        Some(expected) if &expected != actual => Err(AppError::invalid_request("Content-Digest does not match the uploaded content")),
        _ => Ok(()),
    }
}

/// Buffers at most `inline_max` bytes. If the body ends within that and is UTF-8 without a
/// NUL byte, it is stored inline. Otherwise the buffered prefix and the rest of the stream go to object
/// storage, hashed chunk by chunk.
pub async fn ingest<S, E>(
    mut body: S,
    blobs: &dyn BlobStore,
    tenant: Uuid,
    limits: &IngestLimits,
    expected_sha256: Option<[u8; 32]>,
    upload_slots: &Semaphore,
) -> AppResult<Ingested>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: Display,
{
    let mut progress = Progress { hasher: Sha256::new(), size: 0, max_file_bytes: limits.max_file_bytes };
    let mut head: Vec<u8> = Vec::new();
    let mut overflow: Option<Bytes> = None;

    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(interrupted)?;
        progress.absorb(&chunk)?;
        if head.len() + chunk.len() > limits.inline_max {
            overflow = Some(chunk);
            break;
        }
        head.extend_from_slice(&chunk);
    }

    if overflow.is_none() && !head.contains(&NUL) {
        match String::from_utf8(head) {
            Ok(text) => {
                let sha256: [u8; 32] = progress.hasher.finalize().into();
                verify_digest(&sha256, expected_sha256)?;
                return Ok(Ingested { stored: Stored::Inline(text), sha256, size: progress.size });
            }
            Err(not_utf8) => head = not_utf8.into_bytes(),
        }
    }

    let _permit = upload_slots.acquire().await.map_err(|_| AppError::unavailable("server shutting down"))?;
    let key = BlobKey::for_new_blob(&limits.key_prefix, tenant);
    let mut upload = blobs.start_upload(&key).await?;
    let pumped = pump(upload.as_mut(), Bytes::from(head), overflow, &mut body, &mut progress).await;
    if let Err(error) = pumped {
        let _ = upload.abort().await;
        return Err(error);
    }
    upload.finish().await?;

    let sha256: [u8; 32] = progress.hasher.finalize().into();
    if let Err(error) = verify_digest(&sha256, expected_sha256) {
        let _ = blobs.delete(&key).await;
        return Err(error);
    }
    Ok(Ingested { stored: Stored::Blob(key), sha256, size: progress.size })
}

async fn pump<S, E>(
    upload: &mut dyn BlobUpload,
    head: Bytes,
    overflow: Option<Bytes>,
    body: &mut S,
    progress: &mut Progress,
) -> AppResult<()>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: Display,
{
    if !head.is_empty() {
        upload.write(head).await?;
    }
    if let Some(chunk) = overflow {
        upload.write(chunk).await?;
    }
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(interrupted)?;
        progress.absorb(&chunk)?;
        upload.write(chunk).await?;
    }
    Ok(())
}
```

- [ ] **Step 5: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test ingest`
Expected: 6 tests pass.

- [ ] **Step 6: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): streaming ingest with inline/blob decision and hashing

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 12: Audit log, snapshots, and blob claims

**Files:**
- Create: `crates/mindmount-server/src/store/audit.rs`, `store/blob_rows.rs`
- Modify: `crates/mindmount-server/src/store/mod.rs` (add `pub mod audit; pub mod blob_rows;`)
- Create: `crates/mindmount-server/tests/audit.rs`

**Interfaces:**
- Consumes: `Caller`, `FsPath`, `BlobKey`.
- Produces:
  - `store::audit::{ChangeOp, ChangeRecord, SnapshotRecord, RequestContext, record_change, record_snapshot}`
    - `ChangeOp`: `Create`, `Write`, `Edit`, `Move`, `Delete`, `Link`, `Unlink`, `Acl`, `Policy`, `Restore`, `Metadata`; with `as_str()`
    - `RequestContext { operation_id: Uuid, actor: String, context: Option<serde_json::Value> }`, `RequestContext::new(caller: &Caller, context: Option<serde_json::Value>)`
    - `ChangeRecord<'a>` fields: `node_id`, `op`, `path: &FsPath`, `old_path: Option<&FsPath>`, `acl_node_id`, `old_acl_node_id: Option<Uuid>`, `content_sha256: Option<&[u8]>`, `size_bytes: Option<i64>`
    - `record_change(conn, tenant, request: &RequestContext, record: &ChangeRecord<'_>) -> AppResult<i64>` (returns the change id)
    - `SnapshotRecord<'a>` fields: `change_id`, `node_id`, `acl_node_id`, `content: Option<&str>`, `blob_sha256: Option<&[u8]>`, `content_sha256: &[u8]`, `size_bytes: i64`
    - `record_snapshot(conn, tenant, record: &SnapshotRecord<'_>) -> AppResult<()>`
  - `store::blob_rows::claim_blob(conn, tenant, sha256: &[u8], uploaded_key: &BlobKey, size: i64) -> AppResult<BlobKey>`

`claim_blob` implements the writer side of the spec's "Blob lifecycle": the upsert takes the
row lock until commit and returns the key the node must use. If the returned key differs
from `uploaded_key`, the caller deletes `uploaded_key` **after** commit.

- [ ] **Step 1: Write the failing tests**

`tests/audit.rs`:

```rust
mod common;

use mindmount_proto::path::FsPath;
use mindmount_server::auth::Caller;
use mindmount_server::blobs::BlobKey;
use mindmount_server::store::audit::{ChangeOp, ChangeRecord, RequestContext, SnapshotRecord, record_change, record_snapshot};
use mindmount_server::store::blob_rows::claim_blob;
use common::TestApp;
use uuid::Uuid;

#[tokio::test]
async fn records_changes_and_snapshots() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    let request = RequestContext::new(&Caller::root(app.tenant.clone()), Some(serde_json::json!({"k": "v"})));
    let path = FsPath::parse("/a.md").unwrap();
    let node = Uuid::new_v4();
    let carrier = Uuid::new_v4();
    let change_id = record_change(
        &mut tx,
        tenant,
        &request,
        &ChangeRecord {
            node_id: node,
            op: ChangeOp::Create,
            path: &path,
            old_path: None,
            acl_node_id: carrier,
            old_acl_node_id: None,
            content_sha256: Some(&[1, 2, 3]),
            size_bytes: Some(3),
        },
    )
    .await
    .unwrap();
    record_snapshot(
        &mut tx,
        tenant,
        &SnapshotRecord {
            change_id,
            node_id: node,
            acl_node_id: carrier,
            content: Some("abc"),
            blob_sha256: None,
            content_sha256: &[1, 2, 3],
            size_bytes: 3,
        },
    )
    .await
    .unwrap();

    let (op, actor, context): (String, String, serde_json::Value) =
        sqlx::query_as("SELECT op, actor, context FROM changes WHERE id = $1")
            .bind(change_id)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!((op.as_str(), actor.as_str()), ("create", "root"));
    assert_eq!(context["k"], "v");
    let snapshots: i64 = sqlx::query_scalar("SELECT count(*) FROM snapshots WHERE change_id = $1")
        .bind(change_id)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(snapshots, 1);
}

#[tokio::test]
async fn claiming_an_existing_hash_returns_the_existing_key() {
    let app = TestApp::spawn().await;
    let tenant = app.tenant_uuid().await;
    let sha = [7_u8; 32];
    let first = BlobKey::for_new_blob("p", tenant);
    let second = BlobKey::for_new_blob("p", tenant);

    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    assert_eq!(claim_blob(&mut tx, tenant, &sha, &first, 10).await.unwrap(), first);
    tx.commit().await.unwrap();

    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    assert_eq!(claim_blob(&mut tx, tenant, &sha, &second, 10).await.unwrap(), first);
    tx.commit().await.unwrap();
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test audit`
Expected: compile errors.

- [ ] **Step 3: Implement `store/audit.rs`**

```rust
use mindmount_proto::path::FsPath;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::auth::Caller;
use crate::error::AppResult;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeOp {
    Create,
    Write,
    Edit,
    Move,
    Delete,
    Link,
    Unlink,
    Acl,
    Policy,
    Restore,
    Metadata,
}

impl ChangeOp {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Write => "write",
            Self::Edit => "edit",
            Self::Move => "move",
            Self::Delete => "delete",
            Self::Link => "link",
            Self::Unlink => "unlink",
            Self::Acl => "acl",
            Self::Policy => "policy",
            Self::Restore => "restore",
            Self::Metadata => "metadata",
        }
    }
}

/// Shared by every audit row one request writes.
#[derive(Debug, Clone)]
pub struct RequestContext {
    pub operation_id: Uuid,
    pub actor: String,
    pub context: Option<serde_json::Value>,
}

impl RequestContext {
    pub fn new(caller: &Caller, context: Option<serde_json::Value>) -> Self {
        Self { operation_id: Uuid::new_v4(), actor: caller.principal.clone(), context }
    }
}

pub struct ChangeRecord<'a> {
    pub node_id: Uuid,
    pub op: ChangeOp,
    pub path: &'a FsPath,
    pub old_path: Option<&'a FsPath>,
    pub acl_node_id: Uuid,
    pub old_acl_node_id: Option<Uuid>,
    pub content_sha256: Option<&'a [u8]>,
    pub size_bytes: Option<i64>,
}

pub async fn record_change(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    record: &ChangeRecord<'_>,
) -> AppResult<i64> {
    Ok(sqlx::query_scalar(
        "INSERT INTO changes (tenant_id, operation_id, node_id, op, path, old_path, acl_node_id,
                              old_acl_node_id, content_sha256, size_bytes, actor, context)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
         RETURNING id",
    )
    .bind(tenant)
    .bind(request.operation_id)
    .bind(record.node_id)
    .bind(record.op.as_str())
    .bind(record.path.as_str())
    .bind(record.old_path.map(FsPath::as_str))
    .bind(record.acl_node_id)
    .bind(record.old_acl_node_id)
    .bind(record.content_sha256)
    .bind(record.size_bytes)
    .bind(&request.actor)
    .bind(&request.context)
    .fetch_one(&mut *conn)
    .await?)
}

pub struct SnapshotRecord<'a> {
    pub change_id: i64,
    pub node_id: Uuid,
    pub acl_node_id: Uuid,
    pub content: Option<&'a str>,
    pub blob_sha256: Option<&'a [u8]>,
    pub content_sha256: &'a [u8],
    pub size_bytes: i64,
}

pub async fn record_snapshot(conn: &mut PgConnection, tenant: Uuid, record: &SnapshotRecord<'_>) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO snapshots (tenant_id, change_id, node_id, acl_node_id, content, blob_sha256, content_sha256, size_bytes)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(tenant)
    .bind(record.change_id)
    .bind(record.node_id)
    .bind(record.acl_node_id)
    .bind(record.content)
    .bind(record.blob_sha256)
    .bind(record.content_sha256)
    .bind(record.size_bytes)
    .execute(&mut *conn)
    .await?;
    Ok(())
}
```

- [ ] **Step 4: Implement `store/blob_rows.rs`**

```rust
use sqlx::PgConnection;
use uuid::Uuid;

use crate::blobs::BlobKey;
use crate::error::AppResult;

/// Writer side of the blob lifecycle. Must run inside the write transaction, before the node
/// row references the blob. The upsert locks the `blobs` row until commit, so the
/// unreferenced-blob sweep (`FOR UPDATE SKIP LOCKED`) can't collect it meanwhile.
pub async fn claim_blob(
    conn: &mut PgConnection,
    tenant: Uuid,
    sha256: &[u8],
    uploaded_key: &BlobKey,
    size: i64,
) -> AppResult<BlobKey> {
    let key: String = sqlx::query_scalar(
        "INSERT INTO blobs (tenant_id, sha256, object_key, size_bytes) VALUES ($1, $2, $3, $4)
         ON CONFLICT (tenant_id, sha256) DO UPDATE SET last_used_at = now()
         RETURNING object_key",
    )
    .bind(tenant)
    .bind(sha256)
    .bind(uploaded_key.as_str())
    .bind(size)
    .fetch_one(&mut *conn)
    .await?;
    Ok(BlobKey::from_stored(key))
}
```

Add `pub mod audit;` and `pub mod blob_rows;` to `store/mod.rs`.

- [ ] **Step 5: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test audit`
Expected: 2 tests pass.

- [ ] **Step 6: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): audit log, snapshots, blob claims

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 13: `PUT /v1/files/{*path}`, the write path

**Files:**
- Create: `crates/mindmount-server/src/api/headers.rs`, `src/api/files.rs`, `src/store/files.rs`
- Modify: `src/api/mod.rs`, `src/store/mod.rs` (add `pub mod files;`), `src/app.rs` (the concealment middleware)
- Create: `crates/mindmount-server/tests/files_write.rs`

**Interfaces:**
- Consumes: `resolve`, `lock_paths`, `check`, `claim_blob`, `record_change`, `record_snapshot`, `ingest`, `AppState`, `Caller`.
- Produces:
  - `store::files::{Precondition, WriteRequest, WriteOutcome, commit_write, fetch_node, has_descendants}`
    - `Precondition::{None, IfMatch { node_id: Uuid, version: i64 }, CreateOnly}`
    - `WriteRequest<'a>` fields: `path: &FsPath`, `content: &Ingested`, `media_type: Option<String>`, `metadata: Option<Value>`, `external_key: Option<String>`, `precondition: Precondition`
    - `WriteOutcome { node: NodeRow, created: bool, orphaned_upload: Option<BlobKey> }`
    - `commit_write(state: &AppState, tenant: Uuid, caller: &Caller, request: &RequestContext, write: &WriteRequest<'_>) -> AppResult<WriteOutcome>`
    - `fetch_node(conn, tenant, id: Uuid) -> AppResult<NodeRow>`
    - `has_descendants(conn, tenant, path: &FsPath) -> AppResult<bool>`
    - `resolve_and_lock(conn, tenant, path: &FsPath, follow_final: FollowFinal, max_hops: u8) -> AppResult<Option<Resolved>>`: resolve, lock the physical path (exclusive) and its ancestors (shared), then resolve again. Returns `None` if the physical path changed in between, and the caller retries in a new transaction. Plan 2 reuses it for move, delete and ACL changes.
  - `api::headers`:
    - `precondition(&HeaderMap) -> AppResult<Precondition>`
    - `json_header(&HeaderMap, name, max_bytes) -> AppResult<Option<Value>>` (base64 of UTF-8 JSON)
    - `text_header(&HeaderMap, name) -> AppResult<Option<String>>`
    - `content_digest(&HeaderMap) -> AppResult<Option<[u8; 32]>>`
    - `content_length(&HeaderMap) -> Option<u64>`
    - `media_type_for(&HeaderMap, &FsPath) -> Option<String>`
    - constants `CONTEXT_HEADER`, `METADATA_HEADER`, `EXTERNAL_KEY_HEADER`
  - `api::files::path_from_uri(uri: &Uri) -> AppResult<FsPath>`: takes the raw, still-encoded tail after `/v1/files/` and decodes it exactly once (`FsPath::from_url_tail`). Every `/v1/files` handler extracts `OriginalUri`, never `Path<String>`, which would decode a second time.
  - `app::conceal_obstructions`: middleware. When an error response carries an `Obstruction`, it re-authenticates the caller and returns `obstruction.concealed()` (`not_found`) unless the caller can read the obstructing carrier. It applies to every route, so later plans get it for free.
  - The route `PUT /v1/files/{*path}`. It returns `201` when it creates a file and `200` when it updates one, with `ETag` and an `EntryMeta` JSON body.

- [ ] **Step 1: Add the dependency**

```bash
cd crates/mindmount-server && cargo add mime_guess && cd ../..
```

- [ ] **Step 2: Write the failing tests**

`tests/files_write.rs`:

```rust
mod common;

use mindmount_proto::types::EntryMeta;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::{Actor, TestApp};
use reqwest::Method;

async fn count(app: &TestApp, sql: &str) -> i64 {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar(sql).fetch_one(&mut *tx).await.unwrap()
}

#[tokio::test]
async fn creates_then_updates_with_versions_and_audit() {
    let app = TestApp::spawn().await;
    let created = app.root().put_text("/notes/a.md", "one").await;
    assert_eq!(created.status(), 201);
    let etag = created.headers()["etag"].to_str().unwrap().to_owned();
    let entry: EntryMeta = created.json().await.unwrap();
    assert_eq!(entry.version, Some(1));
    assert_eq!(entry.size_bytes, Some(3));
    assert_eq!(entry.media_type.as_deref(), Some("text/markdown"));

    let updated = app
        .root()
        .request(Method::PUT, &Actor::file_url("/notes/a.md"))
        .header("if-match", etag)
        .body("two!")
        .send()
        .await
        .unwrap();
    assert_eq!(updated.status(), 200);
    assert_eq!(updated.json::<EntryMeta>().await.unwrap().version, Some(2));

    assert_eq!(count(&app, "SELECT count(*) FROM changes WHERE path = '/notes/a.md'").await, 2);
    assert_eq!(count(&app, "SELECT count(*) FROM changes WHERE op = 'create'").await, 1);
}

#[tokio::test]
async fn preconditions_are_enforced() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a.md", "x").await;
    let create_only = app
        .root()
        .request(Method::PUT, &Actor::file_url("/a.md"))
        .header("if-none-match", "*")
        .body("y")
        .send()
        .await
        .unwrap();
    assert_eq!(create_only.status(), 412);
    let stale = app
        .root()
        .request(Method::PUT, &Actor::file_url("/a.md"))
        .header("if-match", format!("\"{}:99\"", uuid::Uuid::new_v4()))
        .body("y")
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), 412);
}

#[tokio::test]
async fn structural_conflicts() {
    let app = TestApp::spawn().await;
    app.root().put_text("/f.md", "x").await;
    let under_file = app.root().put_text("/f.md/child.md", "x").await;
    assert_eq!(under_file.status(), 409);
    assert_eq!(under_file.json::<serde_json::Value>().await.unwrap()["code"], "not_a_directory");

    app.root().put_text("/dir/inner.md", "x").await;
    let over_folder = app.root().put_text("/dir", "x").await;
    assert_eq!(over_folder.json::<serde_json::Value>().await.unwrap()["code"], "is_a_directory");
}

#[tokio::test]
async fn structural_errors_do_not_reveal_unreadable_files() {
    let app = TestApp::spawn().await;
    app.root().put_text("/secret.md", "x").await;
    app.make_carrier("/secret.md", &[("user", "bob", true, true)]).await;
    let hidden = app.user("alice").put_text("/secret.md/x.md", "x").await;
    assert_eq!(hidden.status(), 404, "alice must not learn that /secret.md is a file");
    let visible = app.user("bob").put_text("/secret.md/x.md", "x").await;
    assert_eq!(visible.json::<serde_json::Value>().await.unwrap()["code"], "not_a_directory");
}

#[tokio::test]
async fn url_paths_are_decoded_exactly_once() {
    let app = TestApp::spawn().await;
    assert_eq!(app.root().put_text("/a%20b", "literal percent").await.status(), 201);
    assert_eq!(app.root().put_text("/a b", "space").await.status(), 201);
    assert_eq!(count(&app, "SELECT count(*) FROM nodes WHERE path IN ('/a%20b', '/a b')").await, 2);

    let encoded_slash = app.root().request(Method::PUT, "/v1/files/x%2Fy").body("x").send().await.unwrap();
    assert_eq!(encoded_slash.status(), 400);
    assert_eq!(encoded_slash.json::<serde_json::Value>().await.unwrap()["code"], "invalid_path");
}

#[tokio::test]
async fn acl_is_enforced_and_files_keep_their_own_acl() {
    let app = TestApp::spawn().await;
    app.make_carrier("/private", &[("user", "bob", true, true)]).await;
    assert_eq!(app.user("alice").put_text("/private/x.md", "x").await.status(), 404);
    assert_eq!(app.user("alice").scope("fs:read").put_text("/open.md", "x").await.status(), 403);

    app.root().put_text("/secret.md", "v1").await;
    app.make_carrier("/secret.md", &[("user", "bob", true, true)]).await;
    assert_eq!(app.user("bob").put_text("/secret.md", "v2").await.status(), 200);
    assert_eq!(count(&app, "SELECT count(*) FROM nodes WHERE path = '/secret.md' AND acl_node_id = id").await, 1);
    assert_eq!(app.user("alice").put_text("/secret.md", "v3").await.status(), 404);
}

#[tokio::test]
async fn binary_content_is_stored_once_per_hash() {
    let app = TestApp::spawn().await;
    let bytes = vec![0xff_u8; 300_000];
    for path in ["/bin/a.dat", "/bin/b.dat"] {
        let response = app
            .root()
            .request(Method::PUT, &Actor::file_url(path))
            .header("content-type", "application/octet-stream")
            .body(bytes.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 201);
    }
    assert_eq!(count(&app, "SELECT count(*) FROM blobs").await, 1);
    assert_eq!(count(&app, "SELECT count(*) FROM nodes WHERE blob_sha256 IS NOT NULL").await, 2);
}

#[tokio::test]
async fn snapshots_only_where_enabled() {
    let app = TestApp::spawn().await;
    app.make_carrier("/kept", &[("tenant", "*", true, true)]).await;
    app.owner_sql("UPDATE nodes SET snapshots = true WHERE tenant_id = $1 AND path = '/kept'").await;
    app.root().put_text("/kept/a.md", "x").await;
    app.root().put_text("/other/b.md", "x").await;
    assert_eq!(count(&app, "SELECT count(*) FROM snapshots").await, 1);
}

#[tokio::test]
async fn metadata_context_and_external_key_are_stored() {
    let app = TestApp::spawn().await;
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url("/m.md"))
        .header("x-mindmount-metadata", STANDARD.encode(r#"{"source":"drive"}"#))
        .header("x-mindmount-context", STANDARD.encode(r#"{"conversation_id":"c-1"}"#))
        .header("x-mindmount-external-key", "drive:1")
        .body("x")
        .send()
        .await
        .unwrap();
    let entry: EntryMeta = response.json().await.unwrap();
    assert_eq!(entry.metadata.unwrap()["source"], "drive");
    assert_eq!(count(&app, "SELECT count(*) FROM changes WHERE context->>'conversation_id' = 'c-1'").await, 1);

    let clash = app
        .root()
        .request(Method::PUT, &Actor::file_url("/other.md"))
        .header("x-mindmount-external-key", "drive:1")
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(clash.json::<serde_json::Value>().await.unwrap()["code"], "external_key_conflict");
}

#[tokio::test]
async fn writes_through_a_folder_link_land_at_the_target() {
    let app = TestApp::spawn().await;
    app.root().put_text("/conv/c1/seed.md", "x").await;
    app.owner_sql(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, created_by, modified_by)
         SELECT $1, '/conv/c1', 'dir', acl_node_id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'",
    )
    .await;
    app.owner_sql(
        "INSERT INTO nodes (tenant_id, path, kind, target_id, traverse, acl_node_id, created_by, modified_by)
         SELECT $1, '/me/c1', 'link', (SELECT id FROM nodes WHERE tenant_id = $1 AND path = '/conv/c1'), true,
                acl_node_id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'",
    )
    .await;
    assert_eq!(app.root().put_text("/me/c1/new.md", "x").await.status(), 201);
    assert_eq!(count(&app, "SELECT count(*) FROM nodes WHERE path = '/conv/c1/new.md'").await, 1);
}

/// Heavy: run with `cargo test -p mindmount-server --test files_write -- --ignored`.
#[tokio::test]
#[ignore = "uploads 1 GiB"]
async fn one_gib_upload_keeps_memory_bounded() {
    let app = TestApp::spawn().await;
    let before = memory_stats::memory_stats().unwrap().physical_mem;
    let chunk = bytes::Bytes::from(vec![7_u8; 1024 * 1024]);
    let body = futures::stream::iter((0..1024).map(move |_| Ok::<_, std::io::Error>(chunk.clone())));
    let response = app
        .root()
        .request(Method::PUT, &Actor::file_url("/big.bin"))
        .body(reqwest::Body::wrap_stream(body))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    let after = memory_stats::memory_stats().unwrap().physical_mem;
    assert!(after.saturating_sub(before) < 256 * 1024 * 1024, "grew by {} bytes", after - before);
}
```

Add the dev-dependencies: `cargo add --dev memory-stats base64` (from `crates/mindmount-server`).

- [ ] **Step 3: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test files_write`
Expected: the tests fail with 404/405 (no route yet), or compile errors for missing modules.

- [ ] **Step 4: Implement `api/headers.rs`**

```rust
use mindmount_proto::path::FsPath;
use mindmount_proto::types::parse_etag;
use axum::http::{HeaderMap, header};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use crate::error::{AppError, AppResult};
use crate::store::files::Precondition;

pub const CONTEXT_HEADER: &str = "x-mindmount-context";
pub const METADATA_HEADER: &str = "x-mindmount-metadata";
pub const EXTERNAL_KEY_HEADER: &str = "x-mindmount-external-key";
const GENERIC_BINARY: &str = "application/octet-stream";
const SHA256_DIGEST_PREFIX: &str = "sha-256=:";

pub fn text_header(headers: &HeaderMap, name: &str) -> AppResult<Option<String>> {
    headers
        .get(name)
        .map(|v| v.to_str().map(str::to_owned).map_err(|_| AppError::invalid_request(format!("{name} must be ASCII"))))
        .transpose()
}

pub fn precondition(headers: &HeaderMap) -> AppResult<Precondition> {
    if let Some(value) = text_header(headers, header::IF_NONE_MATCH.as_str())? {
        if value.trim() == "*" {
            return Ok(Precondition::CreateOnly);
        }
    }
    match text_header(headers, header::IF_MATCH.as_str())? {
        None => Ok(Precondition::None),
        Some(value) => {
            let (node_id, version) = parse_etag(&value).ok_or_else(|| AppError::invalid_request("malformed If-Match"))?;
            Ok(Precondition::IfMatch { node_id, version })
        }
    }
}

/// Header values carry base64 of UTF-8 JSON so that any characters survive proxies.
pub fn json_header(headers: &HeaderMap, name: &str, max_bytes: usize) -> AppResult<Option<serde_json::Value>> {
    let Some(raw) = text_header(headers, name)? else { return Ok(None) };
    let decoded = STANDARD.decode(raw.trim()).map_err(|_| AppError::invalid_request(format!("{name} must be base64")))?;
    if decoded.len() > max_bytes {
        return Err(AppError::too_large(format!("{name} exceeds {max_bytes} bytes")));
    }
    let value = serde_json::from_slice(&decoded).map_err(|_| AppError::invalid_request(format!("{name} must be JSON")))?;
    Ok(Some(value))
}

/// RFC 9530 `Content-Digest: sha-256=:<base64>:`; other algorithms are ignored.
pub fn content_digest(headers: &HeaderMap) -> AppResult<Option<[u8; 32]>> {
    let Some(raw) = text_header(headers, "content-digest")? else { return Ok(None) };
    for part in raw.split(',').map(str::trim) {
        if let Some(encoded) = part.strip_prefix(SHA256_DIGEST_PREFIX).and_then(|rest| rest.strip_suffix(':')) {
            let bytes = STANDARD.decode(encoded).map_err(|_| AppError::invalid_request("malformed Content-Digest"))?;
            let digest: [u8; 32] = bytes.try_into().map_err(|_| AppError::invalid_request("sha-256 digest must be 32 bytes"))?;
            return Ok(Some(digest));
        }
    }
    Ok(None)
}

pub fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers.get(header::CONTENT_LENGTH)?.to_str().ok()?.parse().ok()
}

/// Explicit Content-Type wins unless it is the generic binary type; otherwise guess from
/// the extension.
pub fn media_type_for(headers: &HeaderMap, path: &FsPath) -> Option<String> {
    let declared = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(';').next().unwrap_or(v).trim().to_owned())
        .filter(|v| !v.is_empty() && v != GENERIC_BINARY);
    declared.or_else(|| mime_guess::from_path(path.name()).first().map(|m| m.essence_str().to_owned()))
}
```

- [ ] **Step 5: Implement `store/files.rs`**

```rust
use mindmount_proto::path::FsPath;
use sqlx::PgConnection;
use uuid::Uuid;

use super::access::{Need, check};
use super::audit::{ChangeOp, ChangeRecord, RequestContext, SnapshotRecord, record_change, record_snapshot};
use super::blob_rows::claim_blob;
use super::locks::lock_paths;
use super::node::{NODE_COLUMNS, NODE_FROM, NodeRow};
use super::resolver::{FollowFinal, Resolved, resolve};
use crate::app::AppState;
use crate::auth::Caller;
use crate::blobs::BlobKey;
use crate::error::{AppError, AppResult};
use crate::ingest::{Ingested, Stored};

/// The spec's limit on re-resolving when a link or ancestor moved between resolve and lock.
const MAX_RESOLVE_RETRIES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Precondition {
    None,
    IfMatch { node_id: Uuid, version: i64 },
    CreateOnly,
}

pub struct WriteRequest<'a> {
    pub path: &'a FsPath,
    pub content: &'a Ingested,
    pub media_type: Option<String>,
    pub metadata: Option<serde_json::Value>,
    pub external_key: Option<String>,
    pub precondition: Precondition,
}

pub struct WriteOutcome {
    pub node: NodeRow,
    pub created: bool,
    /// Our uploaded object when an identical blob already existed; delete it after commit.
    pub orphaned_upload: Option<BlobKey>,
}

pub async fn fetch_node(conn: &mut PgConnection, tenant: Uuid, id: Uuid) -> AppResult<NodeRow> {
    Ok(sqlx::query_as(&format!("SELECT {NODE_COLUMNS} FROM {NODE_FROM} WHERE n.tenant_id = $1 AND n.id = $2"))
        .bind(tenant)
        .bind(id)
        .fetch_one(&mut *conn)
        .await?)
}

pub async fn has_descendants(conn: &mut PgConnection, tenant: Uuid, path: &FsPath) -> AppResult<bool> {
    let (lo, hi) = path.descendant_bounds();
    Ok(sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM nodes WHERE tenant_id = $1 AND path > $2 AND path < $3)")
        .bind(tenant)
        .bind(lo)
        .bind(hi)
        .fetch_one(&mut *conn)
        .await?)
}

/// Resolve, lock the physical path, and resolve again. Returns `None` when the physical path
/// moved in between, and the caller retries in a fresh transaction.
pub async fn resolve_and_lock(
    conn: &mut PgConnection,
    tenant: Uuid,
    path: &FsPath,
    follow_final: FollowFinal,
    max_hops: u8,
) -> AppResult<Option<Resolved>> {
    let first = resolve(conn, tenant, path, follow_final, max_hops).await?;
    lock_paths(conn, tenant, std::slice::from_ref(&first.physical), &first.physical.ancestors()).await?;
    let locked = resolve(conn, tenant, path, follow_final, max_hops).await?;
    Ok((locked.physical == first.physical).then_some(locked))
}

pub async fn commit_write(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    write: &WriteRequest<'_>,
) -> AppResult<WriteOutcome> {
    let max_hops = state.config.limits.max_link_hops;
    for _ in 0..MAX_RESOLVE_RETRIES {
        let mut tx = state.db.tenant_tx(tenant).await?;
        let Some(resolved) = resolve_and_lock(&mut tx, tenant, write.path, FollowFinal::Yes, max_hops).await? else {
            tx.rollback().await?;
            continue;
        };
        check(&mut tx, tenant, caller, &resolved, Need::Write).await?;
        let outcome = write_locked(&mut tx, tenant, request, write, &resolved).await?;
        tx.commit().await?;
        return Ok(outcome);
    }
    Err(AppError::unavailable("the path kept changing during the write; retry"))
}

async fn locked_version(conn: &mut PgConnection, tenant: Uuid, id: Uuid) -> AppResult<i64> {
    Ok(sqlx::query_scalar("SELECT version FROM nodes WHERE tenant_id = $1 AND id = $2 FOR UPDATE")
        .bind(tenant)
        .bind(id)
        .fetch_one(&mut *conn)
        .await?)
}

fn check_precondition(precondition: Precondition, existing: Option<(Uuid, i64)>) -> AppResult<()> {
    match (precondition, existing) {
        (Precondition::CreateOnly, Some(_)) => Err(AppError::version_conflict("file already exists")),
        (Precondition::IfMatch { .. }, None) => Err(AppError::version_conflict("file does not exist")),
        (Precondition::IfMatch { node_id, version }, Some((id, current))) if node_id != id || version != current => {
            Err(AppError::version_conflict("file changed since it was read"))
        }
        _ => Ok(()),
    }
}

async fn ensure_external_key_free(
    conn: &mut PgConnection,
    tenant: Uuid,
    key: &str,
    physical: &FsPath,
) -> AppResult<()> {
    let holder: Option<String> = sqlx::query_scalar("SELECT path FROM nodes WHERE tenant_id = $1 AND external_key = $2")
        .bind(tenant)
        .bind(key)
        .fetch_optional(&mut *conn)
        .await?;
    match holder {
        Some(path) if path != physical.as_str() => Err(AppError::external_key_conflict(key)),
        _ => Ok(()),
    }
}

async fn write_locked(
    conn: &mut PgConnection,
    tenant: Uuid,
    request: &RequestContext,
    write: &WriteRequest<'_>,
    resolved: &Resolved,
) -> AppResult<WriteOutcome> {
    let existing = match &resolved.node {
        Some(node) if node.kind != "file" => return Err(AppError::is_a_directory(&resolved.requested)),
        Some(node) => Some((node.id, locked_version(conn, tenant, node.id).await?)),
        None => None,
    };
    check_precondition(write.precondition, existing)?;
    if existing.is_none() && has_descendants(conn, tenant, &resolved.physical).await? {
        return Err(AppError::is_a_directory(&resolved.requested));
    }
    if let Some(key) = &write.external_key {
        ensure_external_key_free(conn, tenant, key, &resolved.physical).await?;
    }

    let sha = write.content.sha256.as_slice();
    let size = write.content.size as i64;
    let (inline_text, blob_sha, orphaned_upload) = match &write.content.stored {
        Stored::Inline(text) => (Some(text.as_str()), None, None),
        Stored::Blob(uploaded) => {
            let used = claim_blob(conn, tenant, sha, uploaded, size).await?;
            let orphan = (used != *uploaded).then(|| uploaded.clone());
            (None, Some(sha), orphan)
        }
    };

    let node_id: Uuid = match existing {
        Some((id, _)) => sqlx::query_scalar(
            "UPDATE nodes SET content = $3, blob_sha256 = $4, content_sha256 = $5, size_bytes = $6,
                    media_type = coalesce($7, media_type), metadata = coalesce($8, metadata),
                    external_key = coalesce($9, external_key),
                    version = version + 1, modified_by = $10, modified_at = now()
             WHERE tenant_id = $1 AND id = $2 RETURNING id",
        )
        .bind(tenant)
        .bind(id)
        .bind(inline_text)
        .bind(blob_sha)
        .bind(sha)
        .bind(size)
        .bind(&write.media_type)
        .bind(&write.metadata)
        .bind(&write.external_key)
        .bind(&request.actor)
        .fetch_one(&mut *conn)
        .await?,
        None => sqlx::query_scalar(
            "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, external_key, content, blob_sha256,
                                content_sha256, size_bytes, media_type, metadata, created_by, modified_by)
             VALUES ($1, $2, 'file', $3, $4, $5, $6, $7, $8, $9, coalesce($10, '{}'::jsonb), $11, $11)
             RETURNING id",
        )
        .bind(tenant)
        .bind(resolved.physical.as_str())
        .bind(resolved.carrier_id)
        .bind(&write.external_key)
        .bind(inline_text)
        .bind(blob_sha)
        .bind(sha)
        .bind(size)
        .bind(&write.media_type)
        .bind(&write.metadata)
        .bind(&request.actor)
        .fetch_one(&mut *conn)
        .await?,
    };

    let node = fetch_node(conn, tenant, node_id).await?;
    let change_id = record_change(
        conn,
        tenant,
        request,
        &ChangeRecord {
            node_id,
            op: if existing.is_some() { ChangeOp::Write } else { ChangeOp::Create },
            path: &resolved.physical,
            old_path: None,
            acl_node_id: node.acl_node_id,
            old_acl_node_id: None,
            content_sha256: Some(sha),
            size_bytes: Some(size),
        },
    )
    .await?;
    if resolved.snapshots {
        record_snapshot(
            conn,
            tenant,
            &SnapshotRecord {
                change_id,
                node_id,
                acl_node_id: node.acl_node_id,
                content: inline_text,
                blob_sha256: blob_sha,
                content_sha256: sha,
                size_bytes: size,
            },
        )
        .await?;
    }
    Ok(WriteOutcome { node, created: existing.is_none(), orphaned_upload })
}
```

The `UPDATE` never touches `acl_node_id`, so a file that is its own carrier stays one (spec
review fix #1). Only the `INSERT` uses the inherited `resolved.carrier_id`.

- [ ] **Step 6: Implement `api/files.rs` (PUT) and the route**

`src/api/files.rs`:

```rust
use mindmount_proto::path::FsPath;
use axum::Json;
use axum::body::Body;
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use uuid::Uuid;

use super::headers::{
    CONTEXT_HEADER, EXTERNAL_KEY_HEADER, METADATA_HEADER, content_digest, content_length, json_header,
    media_type_for, precondition, text_header,
};
use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
use crate::ingest::{IngestLimits, ingest};
use crate::store::access::{Need, check};
use crate::store::audit::RequestContext;
use crate::store::files::{WriteRequest, commit_write};
use crate::store::resolver::{FollowFinal, resolve};

const FILES_URL_PREFIX: &str = "/v1/files/";

/// The raw tail is still percent-encoded. axum's `Path` extractor would decode it, and
/// `from_url_tail` decodes each segment again: `%2520` would become a space and `%2F` would
/// split a segment. Taking the tail from the URI keeps decoding to exactly once.
pub fn path_from_uri(uri: &Uri) -> AppResult<FsPath> {
    let tail = uri.path().strip_prefix(FILES_URL_PREFIX).unwrap_or("");
    FsPath::from_url_tail(tail).map_err(AppError::invalid_path)
}

/// Fails fast on access and structure problems before any bytes are uploaded. The write
/// transaction re-checks everything under locks.
async fn preflight_write(state: &AppState, tenant: Uuid, caller: &Caller, path: &FsPath) -> AppResult<()> {
    let mut tx = state.db.tenant_tx(tenant).await?;
    let resolved = resolve(&mut tx, tenant, path, FollowFinal::Yes, state.config.limits.max_link_hops).await?;
    check(&mut tx, tenant, caller, &resolved, Need::Write).await?;
    if resolved.node.as_ref().is_some_and(|n| n.kind != "file") {
        return Err(AppError::is_a_directory(path));
    }
    tx.rollback().await?;
    Ok(())
}

pub async fn put_file(
    State(state): State<AppState>,
    caller: Caller,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Body,
) -> AppResult<Response> {
    caller.require_write()?;
    let path = path_from_uri(&uri)?;
    if path.is_root() {
        return Err(AppError::is_a_directory(&path));
    }
    let limits = &state.config.limits;
    if content_length(&headers).is_some_and(|len| len > limits.max_file_bytes) {
        return Err(AppError::too_large(format!("file exceeds {} bytes", limits.max_file_bytes)));
    }
    let precondition = precondition(&headers)?;
    let metadata = json_header(&headers, METADATA_HEADER, limits.metadata_header_max_bytes)?;
    let context = json_header(&headers, CONTEXT_HEADER, limits.context_header_max_bytes)?;
    let external_key = text_header(&headers, EXTERNAL_KEY_HEADER)?;
    let expected_digest = content_digest(&headers)?;
    let media_type = media_type_for(&headers, &path);

    let tenant = state.tenant_id(&caller).await?;
    preflight_write(&state, tenant, &caller, &path).await?;

    let ingest_limits = IngestLimits {
        inline_max: limits.inline_text_max_bytes,
        max_file_bytes: limits.max_file_bytes,
        key_prefix: state.config.blobs.prefix.clone(),
    };
    let ingested = ingest(
        Box::pin(body.into_data_stream()),
        state.blobs.as_ref(),
        tenant,
        &ingest_limits,
        expected_digest,
        &state.upload_slots,
    )
    .await?;

    let request = RequestContext::new(&caller, context);
    let write = WriteRequest { path: &path, content: &ingested, media_type, metadata, external_key, precondition };
    let outcome = commit_write(&state, tenant, &caller, &request, &write).await?;
    if let Some(orphan) = outcome.orphaned_upload {
        let blobs = state.blobs.clone();
        tokio::spawn(async move {
            if let Err(error) = blobs.delete(&orphan).await {
                tracing::warn!(%error, key = orphan.as_str(), "failed to delete duplicate upload; the orphan sweep will remove it");
            }
        });
    }

    let entry = outcome.node.to_entry(&path, true);
    let status = if outcome.created { StatusCode::CREATED } else { StatusCode::OK };
    let mut response = (status, Json(&entry)).into_response();
    if let Some(etag) = entry.etag.as_deref().and_then(|e| HeaderValue::from_str(e).ok()) {
        response.headers_mut().insert(header::ETAG, etag);
    }
    Ok(response)
}
```

`src/api/mod.rs`:

```rust
pub mod files;
pub mod headers;

use axum::Router;
use axum::routing::put;

use crate::app::AppState;

pub fn routes() -> Router<AppState> {
    Router::new().route("/v1/files/{*path}", put(files::put_file))
}
```

Add `pub mod files;` to `store/mod.rs`.

Conceal structural errors in `src/app.rs`. Add the middleware below, and layer it inside
`request_id` so the replacement error still carries the request id. Change the existing
imports `use axum::response::Response;` and `use crate::error::{AppError, AppResult, REQUEST_ID};`
to the first and third lines here:

```rust
use axum::response::{IntoResponse, Response};
use axum::http::HeaderMap;
use crate::error::{AppError, AppResult, Obstruction, REQUEST_ID};
use crate::store::access::carrier_perm;

/// A structural error (a file where a folder was expected) names a node the caller may not
/// be allowed to see. Unless the caller can read that node, answer as if the path did not exist.
async fn conceal_obstructions(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let headers = request.headers().clone();
    let response = next.run(request).await;
    let Some(obstruction) = response.extensions().get::<Obstruction>().cloned() else {
        return response;
    };
    match obstruction_is_readable(&state, &headers, obstruction.carrier).await {
        Ok(true) => response,
        _ => obstruction.concealed().into_response(),
    }
}

async fn obstruction_is_readable(state: &AppState, headers: &HeaderMap, carrier: Uuid) -> AppResult<bool> {
    let caller = state.auth.authenticate(headers)?;
    let tenant = state.tenant_id(&caller).await?;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    Ok(carrier_perm(&mut tx, tenant, &caller, carrier).await?.read)
}
```

In `router`:

```rust
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .merge(crate::api::routes())
        .layer(middleware::from_fn_with_state(state.clone(), conceal_obstructions))
        .layer(middleware::from_fn(request_id))
        .layer(tower_http::trace::TraceLayer::new_for_http())
        .with_state(state)
}
```

Per-item errors written inside a `200` body (Plan 2's `read-batch`) never pass through this
middleware. Those call sites must apply the same rule themselves.

Tenant settings (Plan 2) will replace `limits.inline_text_max_bytes` with the per-tenant
value. The limit is read in exactly one place (the `IngestLimits` above), to keep that
change small.

- [ ] **Step 7: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test files_write`
Expected: 10 tests pass; 1 ignored.

Run: `cargo test -p mindmount-server --test files_write -- --ignored`
Expected: the 1 GiB test passes.

- [ ] **Step 8: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): PUT files with locks, preconditions, dedup, audit, snapshots

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 14: `GET` and `HEAD /v1/files/{*path}`

**Files:**
- Modify: `src/api/headers.rs` (add `byte_range`), `src/api/files.rs` (add `get_file`, `head_file`), `src/api/mod.rs` (route)
- Modify: `src/store/files.rs` (add `read_inline_content`, `blob_object_key`)
- Create: `crates/mindmount-server/tests/files_read.rs`
- Modify: `tests/health.rs` (remove the `#[ignore]` from `errors_carry_the_request_id`)

**Interfaces:**
- Consumes: `resolve`, `check`, `BlobStore::get`, `BlobStore::presign_get`, `etag`, `Db::tenant_read_tx`, `path_from_uri`.
- Produces:
  - In `api/files.rs`: `FileRead { node, payload, size: u64, range }`. `size` is the length of the representation actually loaded, and `file_headers(response, read: &FileRead, range)` uses it. Reads run in `tenant_read_tx`, and the range is computed from `size` after the content is loaded, so slicing can never go out of bounds.
  - `api::headers::byte_range(&HeaderMap, size: u64) -> Option<ByteRange>`: a single range (`bytes=a-b`, `bytes=a-`, `bytes=-n`). Invalid or unsatisfiable ranges give `None`, and the full body is served.
  - `store::files::read_inline_content(conn, tenant, node_id) -> AppResult<String>`
  - `store::files::blob_object_key(conn, tenant, sha256: &[u8]) -> AppResult<BlobKey>`
  - `GET /v1/files/{*path}?redirect=presigned`:
    - `200` / `206` / `304` / `302`;
    - headers `ETag`, `Content-Type`, `Content-Length`, `Accept-Ranges: bytes`, and `Content-Range` on `206`.
  - `HEAD /v1/files/{*path}`: the same headers, no body, and never touches S3.

- [ ] **Step 1: Write the failing tests**

`tests/files_read.rs`:

```rust
mod common;

use common::{Actor, TestApp};
use reqwest::Method;

#[tokio::test]
async fn reads_inline_text_with_headers() {
    let app = TestApp::spawn().await;
    let put = app.root().put_text("/a.md", "hello world").await;
    let etag = put.headers()["etag"].to_str().unwrap().to_owned();

    let response = app.root().get_file("/a.md").await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["etag"], etag.as_str());
    assert_eq!(response.headers()["content-type"], "text/markdown");
    assert_eq!(response.headers()["content-length"], "11");
    assert_eq!(response.headers()["accept-ranges"], "bytes");
    assert_eq!(response.text().await.unwrap(), "hello world");

    let not_modified = app
        .root()
        .request(Method::GET, &Actor::file_url("/a.md"))
        .header("if-none-match", &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(not_modified.status(), 304);
}

#[tokio::test]
async fn serves_ranges_for_inline_and_blob_files() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a.md", "hello world").await;
    let partial = app
        .root()
        .request(Method::GET, &Actor::file_url("/a.md"))
        .header("range", "bytes=6-10")
        .send()
        .await
        .unwrap();
    assert_eq!(partial.status(), 206);
    assert_eq!(partial.headers()["content-range"], "bytes 6-10/11");
    assert_eq!(partial.text().await.unwrap(), "world");

    let data: Vec<u8> = (0..400_000_u32).map(|i| (i % 251) as u8).collect();
    app.root()
        .request(Method::PUT, &Actor::file_url("/b.bin"))
        .body(data.clone())
        .send()
        .await
        .unwrap();
    let full = app.root().get_file("/b.bin").await.bytes().await.unwrap();
    assert_eq!(full.as_ref(), data.as_slice());
    let tail = app
        .root()
        .request(Method::GET, &Actor::file_url("/b.bin"))
        .header("range", "bytes=-10")
        .send()
        .await
        .unwrap();
    assert_eq!(tail.status(), 206);
    assert_eq!(tail.bytes().await.unwrap().as_ref(), &data[data.len() - 10..]);
}

#[tokio::test]
async fn presigned_redirect_only_for_blobs() {
    let app = TestApp::spawn().await;
    app.root()
        .request(Method::PUT, &Actor::file_url("/b.bin"))
        .body(vec![0xff_u8; 300_000])
        .send()
        .await
        .unwrap();
    let no_redirect = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
    let response = no_redirect
        .get(app.url(&format!("{}?redirect=presigned", Actor::file_url("/b.bin"))))
        .header("x-mindmount-tenant", &app.tenant)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 302);
    assert!(response.headers()["location"].to_str().unwrap().contains("X-Amz-Signature"));
}

#[tokio::test]
async fn head_returns_headers_without_body() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a.md", "hello").await;
    let response = app.root().request(Method::HEAD, &Actor::file_url("/a.md")).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-length"], "5");
    assert!(response.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn missing_folder_and_unreadable_paths() {
    let app = TestApp::spawn().await;
    assert_eq!(app.root().get_file("/missing.md").await.status(), 404);
    app.make_carrier("/dir", &[("user", "bob", true, true)]).await;
    let folder = app.root().get_file("/dir").await;
    assert_eq!(folder.status(), 409);
    app.root().put_text("/dir/x.md", "x").await;
    assert_eq!(app.user("alice").get_file("/dir/x.md").await.status(), 404);
}

#[tokio::test]
async fn small_content_with_nul_round_trips() {
    let app = TestApp::spawn().await;
    let written = app.root().request(Method::PUT, &Actor::file_url("/nul.bin")).body(b"a\0b".to_vec()).send().await.unwrap();
    assert_eq!(written.status(), 201);
    let read = app.root().get_file("/nul.bin").await;
    assert_eq!(read.headers()["content-length"], "3");
    assert_eq!(read.bytes().await.unwrap().as_ref(), b"a\0b");
}

#[tokio::test]
async fn reads_through_a_file_link() {
    let app = TestApp::spawn().await;
    app.root().put_text("/real.md", "target").await;
    app.owner_sql(
        "INSERT INTO nodes (tenant_id, path, kind, target_id, traverse, acl_node_id, created_by, modified_by)
         SELECT $1, '/alias.md', 'link', (SELECT id FROM nodes WHERE tenant_id = $1 AND path = '/real.md'), false,
                acl_node_id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'",
    )
    .await;
    assert_eq!(app.root().get_file("/alias.md").await.text().await.unwrap(), "target");
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test files_read`
Expected: failures with `405 Method Not Allowed` (GET is not routed yet).

- [ ] **Step 3: Add `byte_range` to `api/headers.rs`**

```rust
use crate::blobs::ByteRange;

/// One `bytes=` range. Anything else (multiple ranges, malformed, unsatisfiable) gives
/// `None`, and the full body is served, which HTTP permits.
pub fn byte_range(headers: &HeaderMap, size: u64) -> Option<ByteRange> {
    let spec = headers.get(header::RANGE)?.to_str().ok()?.strip_prefix("bytes=")?;
    if spec.contains(',') || size == 0 {
        return None;
    }
    let (start, end) = spec.split_once('-')?;
    let (start, end_inclusive) = match (start.trim(), end.trim()) {
        ("", suffix) => {
            let len: u64 = suffix.parse().ok()?;
            (size.saturating_sub(len), size - 1)
        }
        (start, "") => (start.parse().ok()?, size - 1),
        (start, end) => (start.parse().ok()?, end.parse::<u64>().ok()?.min(size - 1)),
    };
    (start <= end_inclusive && start < size).then_some(ByteRange { start, end_exclusive: end_inclusive + 1 })
}
```

- [ ] **Step 4: Add the read helpers to `store/files.rs`**

```rust
pub async fn read_inline_content(conn: &mut PgConnection, tenant: Uuid, node_id: Uuid) -> AppResult<String> {
    Ok(sqlx::query_scalar("SELECT content FROM nodes WHERE tenant_id = $1 AND id = $2")
        .bind(tenant)
        .bind(node_id)
        .fetch_one(&mut *conn)
        .await?)
}

pub async fn blob_object_key(conn: &mut PgConnection, tenant: Uuid, sha256: &[u8]) -> AppResult<BlobKey> {
    let key: String = sqlx::query_scalar("SELECT object_key FROM blobs WHERE tenant_id = $1 AND sha256 = $2")
        .bind(tenant)
        .bind(sha256)
        .fetch_one(&mut *conn)
        .await?;
    Ok(BlobKey::from_stored(key))
}
```

- [ ] **Step 5: Add `get_file` and `head_file` to `api/files.rs`**

```rust
use mindmount_proto::types::etag;
use axum::extract::Query;
use serde::Deserialize;

use super::headers::byte_range;
use crate::blobs::ByteRange;
use crate::store::files::{blob_object_key, read_inline_content};
use crate::store::node::NodeRow;

const PRESIGNED_REDIRECT: &str = "presigned";
const DEFAULT_MEDIA_TYPE: &str = "application/octet-stream";

#[derive(Deserialize, Default)]
pub struct ReadQuery {
    pub redirect: Option<String>,
}

enum Payload {
    Headers,
    Inline(String),
    Blob(crate::blobs::BlobKey),
    Redirect(String),
}

struct FileRead {
    node: NodeRow,
    payload: Payload,
    /// Bytes in the representation served: the inline text's own length, or the node's size
    /// for a blob. Headers and ranges use this, never a separately read value.
    size: u64,
    range: Option<ByteRange>,
}

/// Runs in one read-only snapshot (`tenant_read_tx`), so the version, size and content all
/// describe the same write even while another request overwrites the file.
async fn load_file(
    state: &AppState,
    caller: &Caller,
    path: &FsPath,
    headers: &HeaderMap,
    query: &ReadQuery,
    want_body: bool,
) -> AppResult<Result<FileRead, Response>> {
    caller.require_read()?;
    let tenant = state.tenant_id(caller).await?;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(&mut tx, tenant, path, FollowFinal::Yes, state.config.limits.max_link_hops).await?;
    check(&mut tx, tenant, caller, &resolved, Need::Read).await?;
    let node = resolved.node.ok_or_else(|| AppError::not_found(path))?;
    if node.kind != "file" {
        return Err(AppError::is_a_directory(path));
    }
    let tag = etag(node.id, node.version);
    if headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()) == Some(tag.as_str()) {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        response.headers_mut().insert(header::ETAG, HeaderValue::from_str(&tag).expect("etag is ASCII"));
        return Ok(Err(response));
    }
    let recorded_size = node.size_bytes.unwrap_or(0) as u64;
    let (payload, size) = match (&node.blob_sha256, want_body) {
        (_, false) => (Payload::Headers, recorded_size),
        (None, true) => {
            let text = read_inline_content(&mut tx, tenant, node.id).await?;
            let size = text.len() as u64;
            (Payload::Inline(text), size)
        }
        (Some(sha), true) => {
            let key = blob_object_key(&mut tx, tenant, sha).await?;
            if query.redirect.as_deref() == Some(PRESIGNED_REDIRECT) {
                let ttl = std::time::Duration::from_secs(state.config.limits.presign_ttl_secs);
                (Payload::Redirect(state.blobs.presign_get(&key, ttl).await?), recorded_size)
            } else {
                (Payload::Blob(key), recorded_size)
            }
        }
    };
    tx.commit().await?;
    let range = byte_range(headers, size);
    Ok(Ok(FileRead { node, payload, size, range }))
}

fn file_headers(response: &mut Response, read: &FileRead, range: Option<ByteRange>) {
    let size = read.size;
    let headers = response.headers_mut();
    let set = |headers: &mut HeaderMap, name: header::HeaderName, value: String| {
        if let Ok(value) = HeaderValue::from_str(&value) {
            headers.insert(name, value);
        }
    };
    set(headers, header::ETAG, etag(read.node.id, read.node.version));
    set(headers, header::CONTENT_TYPE, read.node.media_type.clone().unwrap_or_else(|| DEFAULT_MEDIA_TYPE.to_owned()));
    set(headers, header::ACCEPT_RANGES, "bytes".to_owned());
    match range {
        Some(r) => {
            set(headers, header::CONTENT_LENGTH, (r.end_exclusive - r.start).to_string());
            set(headers, header::CONTENT_RANGE, format!("bytes {}-{}/{size}", r.start, r.end_exclusive - 1));
        }
        None => set(headers, header::CONTENT_LENGTH, size.to_string()),
    }
}

/// `byte_range` clamps to `size`, which for inline content is the text's own length, so
/// the slice is always in bounds.
fn inline_body(text: &str, range: Option<ByteRange>) -> bytes::Bytes {
    let bytes = bytes::Bytes::copy_from_slice(text.as_bytes());
    match range {
        Some(r) => bytes.slice(r.start as usize..r.end_exclusive as usize),
        None => bytes,
    }
}

pub async fn get_file(
    State(state): State<AppState>,
    caller: Caller,
    OriginalUri(uri): OriginalUri,
    Query(query): Query<ReadQuery>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let path = path_from_uri(&uri)?;
    let read = match load_file(&state, &caller, &path, &headers, &query, true).await? {
        Ok(read) => read,
        Err(not_modified) => return Ok(not_modified),
    };
    let status = if read.range.is_some() { StatusCode::PARTIAL_CONTENT } else { StatusCode::OK };
    let mut response = match &read.payload {
        Payload::Redirect(url) => {
            let mut response = StatusCode::FOUND.into_response();
            response.headers_mut().insert(header::LOCATION, HeaderValue::from_str(url).map_err(|_| AppError::internal("bad presigned url"))?);
            return Ok(response);
        }
        Payload::Inline(text) => (status, inline_body(text, read.range)).into_response(),
        Payload::Blob(key) => (status, Body::from_stream(state.blobs.get(key, read.range).await?)).into_response(),
        Payload::Headers => status.into_response(),
    };
    file_headers(&mut response, &read, read.range);
    Ok(response)
}

pub async fn head_file(
    State(state): State<AppState>,
    caller: Caller,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> AppResult<Response> {
    let path = path_from_uri(&uri)?;
    let read = match load_file(&state, &caller, &path, &headers, &ReadQuery::default(), false).await? {
        Ok(read) => read,
        Err(not_modified) => return Ok(not_modified),
    };
    let mut response = StatusCode::OK.into_response();
    file_headers(&mut response, &read, None);
    Ok(response)
}
```

`Body` is already imported in `files.rs` from Task 13.

- [ ] **Step 6: Route GET and HEAD**

In `src/api/mod.rs`, change the route to:

```rust
use axum::routing::{get, put};

pub fn routes() -> Router<AppState> {
    Router::new().route(
        "/v1/files/{*path}",
        get(files::get_file).head(files::head_file).put(files::put_file),
    )
}
```

The explicit `.head(...)` takes precedence over axum's automatic HEAD-from-GET, so a HEAD request never opens an S3 stream.

- [ ] **Step 7: Enable the request-id error test**

Remove `#[ignore = "enabled in Task 14"]` from `errors_carry_the_request_id` in `tests/health.rs`.

- [ ] **Step 8: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test files_read --test health`
Expected: 7 + 2 tests pass.

- [ ] **Step 9: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): GET/HEAD files with ranges, ETags, presigned redirects

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 15: `GET /v1/stat` and `GET /v1/list`

**Files:**
- Create: `crates/mindmount-server/src/store/listing.rs`, `src/api/browse.rs`
- Modify: `src/store/mod.rs` (add `pub mod listing;`), `src/api/mod.rs` (routes)
- Create: `crates/mindmount-server/tests/browse.rs`

**Interfaces:**
- Consumes: `resolve`, `check`, `paths_allow`, `carrier_perm`, `readable_carrier_ids`, `NodeRow::to_entry`, `EntryMeta::implicit_dir`.
- Produces:
  - `store::listing::{ListedChild, list_children, has_readable_descendant}`
    - `ListedChild { name: String, explicit_kind: Option<String> }`
    - `list_children(conn, tenant, folder: &FsPath, readable: Option<&[Uuid]>, after: Option<&str>, limit: usize) -> AppResult<Vec<ListedChild>>`: sorted by name in byte order, and complete across pages. Implicit folders displaced in path order (`notes/` after `notes.md`) are found by a batched probe. It returns up to `limit + 1` children, so the caller can tell there is a next page. Plan 3's `tree` walks folders through this function, so it inherits the fix.
    - `has_readable_descendant(conn, tenant, folder: &FsPath, readable: Option<&[Uuid]>) -> AppResult<bool>`
  - `GET /v1/stat?path=` returns `EntryMeta`.
  - `GET /v1/list?path=&cursor=&limit=` returns `ListResponse`:
    - `limit` defaults to 100 and is capped at `limits.list_max`;
    - `next_cursor` is the last name returned when more children exist.

**Listing algorithm** (the index skip-scan benchmarked during design):
1. Find the first readable row under the folder.
2. Take its first path segment as a child.
3. Jump: if the row is deeper than one level, to `prefix || child || '0'`, past that child's whole subtree; if it is a direct child, to `path || chr(1)`.
4. Repeat, for at most `2 * limit + 2` steps.
5. **Probe for displaced folders.** Children are listed by name, but the walk runs in path
   order, and the two disagree: every byte below `/` (space, `!`, `-`, `.`, …) sorts before
   `/`. So `notes-old.md` and `notes.md` come before the rows of folder `notes/` in the
   index, although `notes` comes first by name. A walk that stops early would drop `notes`
   for good, because the next page starts after a cursor that is already past it. The only
   folders that can be missed this way are proper prefixes of walked names, followed by a
   byte below `/` (proof in the code comment). One batched query probes those candidates
   for a readable row below them. The results are merged, sorted by name, and truncated.

An anchor row `a` sorts before its sibling `a.txt`, which sorts before `a/…`, so a folder can
be visited twice. `DISTINCT ON (child)` removes the duplicate and keeps the explicit row.

**Restriction:** in v1, a `paths`-restricted token can only list paths inside its allowed
prefixes. Listing an ancestor of an allowed prefix returns `forbidden`.

- [ ] **Step 1: Write the failing tests**

`tests/browse.rs`:

```rust
mod common;

use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, ListResponse, NodeKind};
use mindmount_server::api::browse::{self, ListQuery};
use mindmount_server::auth::{Caller, Scopes};
use axum::Json;
use axum::extract::{Query, State};
use common::{Actor, TestApp};
use reqwest::Method;

async fn list(actor: &Actor<'_>, path: &str, cursor: Option<&str>, limit: usize) -> ListResponse {
    let mut query = vec![("path", path.to_owned()), ("limit", limit.to_string())];
    if let Some(cursor) = cursor {
        query.push(("cursor", cursor.to_owned()));
    }
    let response = actor.request(Method::GET, "/v1/list").query(&query).send().await.unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap_or_default());
    response.json().await.unwrap()
}

fn names(listing: &ListResponse) -> Vec<String> {
    listing.entries.iter().map(|e| e.name.clone()).collect()
}

#[tokio::test]
async fn lists_files_and_implicit_folders_in_byte_order() {
    let app = TestApp::spawn().await;
    for path in ["/b.md", "/a/x.md", "/a/y/z.md", "/a.txt", "/C.md"] {
        app.root().put_text(path, "x").await;
    }
    let root = list(&app.root(), "/", None, 100).await;
    assert_eq!(names(&root), vec!["C.md", "a", "a.txt", "b.md"]);
    let folder = root.entries.iter().find(|e| e.name == "a").unwrap();
    assert!(folder.implicit);
    assert_eq!(folder.kind, NodeKind::Dir);
    assert_eq!(names(&list(&app.root(), "/a", None, 100).await), vec!["x.md", "y"]);
}

#[tokio::test]
async fn anchor_with_children_is_listed_once() {
    let app = TestApp::spawn().await;
    app.root().put_text("/p/a/inner.md", "x").await;
    app.root().put_text("/p/a.txt", "x").await;
    app.make_carrier("/p/a", &[("tenant", "*", true, true)]).await;
    let listing = list(&app.root(), "/p", None, 100).await;
    assert_eq!(names(&listing), vec!["a", "a.txt"]);
    assert!(!listing.entries[0].implicit, "the anchor row is explicit");
}

#[tokio::test]
async fn paginates_without_duplicates() {
    let app = TestApp::spawn().await;
    for i in 0..5 {
        app.root().put_text(&format!("/d/f{i}.md"), "x").await;
    }
    app.root().put_text("/d/f2/deeper.md", "x").await;
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = list(&app.root(), "/d", cursor.as_deref(), 2).await;
        seen.extend(names(&page));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(seen, vec!["f0.md", "f1.md", "f2", "f2.md", "f3.md", "f4.md"]);
}

#[tokio::test]
async fn hides_unreadable_content_and_shows_folders_on_the_way_to_readable_content() {
    let app = TestApp::spawn().await;
    app.root().put_text("/private/s.md", "x").await;
    app.root().put_text("/org/conv/c1/t.md", "x").await;
    app.make_carrier("/private", &[("user", "bob", true, true)]).await;
    app.make_carrier("/org", &[]).await;
    app.make_carrier("/org/conv/c1", &[("user", "alice", true, true)]).await;

    let alice = app.user("alice");
    let root = list(&alice, "/", None, 100).await;
    assert_eq!(names(&root), vec!["org"]);
    assert_eq!(names(&list(&alice, "/org", None, 100).await), vec!["conv"]);
    assert_eq!(names(&list(&alice, "/org/conv", None, 100).await), vec!["c1"]);
}

#[tokio::test]
async fn links_are_listed_only_when_the_target_is_readable() {
    let app = TestApp::spawn().await;
    app.root().put_text("/conv/c1/t.md", "x").await;
    app.root().put_text("/conv/c2/t.md", "x").await;
    app.make_carrier("/conv/c1", &[("user", "alice", true, true)]).await;
    app.make_carrier("/conv/c2", &[("user", "bob", true, true)]).await;
    for (link, target) in [("/me/c1", "/conv/c1"), ("/me/c2", "/conv/c2")] {
        app.owner_sql(&format!(
            "INSERT INTO nodes (tenant_id, path, kind, target_id, traverse, acl_node_id, created_by, modified_by)
             SELECT $1, '{link}', 'link', (SELECT id FROM nodes WHERE tenant_id = $1 AND path = '{target}'), true,
                    acl_node_id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'"
        ))
        .await;
    }
    let listing = list(&app.user("alice"), "/me", None, 100).await;
    assert_eq!(names(&listing), vec!["c1"]);
    assert_eq!(listing.entries[0].kind, NodeKind::Link);
    assert_eq!(listing.entries[0].link_target.as_ref().unwrap().as_str(), "/conv/c1");

    let through = list(&app.user("alice"), "/me/c1", None, 100).await;
    assert_eq!(through.entries[0].path.as_str(), "/me/c1/t.md", "virtual path is kept");
}

async fn all_pages(actor: &Actor<'_>, path: &str, limit: usize) -> Vec<String> {
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = list(actor, path, cursor.as_deref(), limit).await;
        seen.extend(names(&page));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => return seen,
        }
    }
}

/// Bytes below `/` sort before it, so `notes-1.md`…`notes.md` come before the rows of the
/// folder `notes/` in the index. With enough such siblings the walk stops before reaching
/// `notes/`; the folder must still appear, first and exactly once.
#[tokio::test]
async fn folders_that_prefix_a_sibling_name_are_never_skipped() {
    let app = TestApp::spawn().await;
    for path in ["/n/notes/x.md", "/n/notes-1.md", "/n/notes-2.md", "/n/notes-3.md", "/n/notes-4.md", "/n/notes.md"] {
        app.root().put_text(path, "x").await;
    }
    let expected = vec!["notes", "notes-1.md", "notes-2.md", "notes-3.md", "notes-4.md", "notes.md"];
    for limit in 1..=3 {
        assert_eq!(all_pages(&app.root(), "/n", limit).await, expected, "limit {limit}");
    }

    for path in ["/s/a!", "/s/a#", "/s/a$", "/s/a%", "/s/a/x"] {
        app.root().put_text(path, "x").await;
    }
    assert_eq!(all_pages(&app.root(), "/s", 1).await, vec!["a", "a!", "a#", "a$", "a%"]);
}

async fn link_folder(app: &TestApp, link: &str, target: &str) {
    app.owner_sql(&format!(
        "INSERT INTO nodes (tenant_id, path, kind, acl_node_id, created_by, modified_by)
         SELECT $1, '{target}', 'dir', acl_node_id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'
         ON CONFLICT DO NOTHING"
    ))
    .await;
    let link_parent = link.rsplit_once('/').map(|(parent, _)| if parent.is_empty() { "/" } else { parent }).unwrap();
    app.owner_sql(&format!(
        "INSERT INTO nodes (tenant_id, path, kind, target_id, traverse, acl_node_id, created_by, modified_by)
         SELECT $1, '{link}', 'link', t.id, true,
                (SELECT acl_node_id FROM nodes WHERE tenant_id = $1 AND path = ANY(ARRAY['/', '{link_parent}'])
                 ORDER BY length(path) DESC LIMIT 1),
                't', 't'
         FROM nodes t WHERE t.tenant_id = $1 AND t.path = '{target}'"
    ))
    .await;
}

#[tokio::test]
async fn listing_through_an_unreadable_link_is_not_found() {
    let app = TestApp::spawn().await;
    app.root().put_text("/shared/doc.md", "x").await;
    app.make_carrier("/private", &[("user", "bob", true, true)]).await;
    link_folder(&app, "/private/alias", "/shared").await;

    let alice = app.user("alice");
    assert_eq!(names(&list(&alice, "/shared", None, 100).await), vec!["doc.md"]);
    let hidden = alice.request(Method::GET, "/v1/list").query(&[("path", "/private/alias")]).send().await.unwrap();
    assert_eq!(hidden.status(), 404, "a link alice cannot read must not work, even to readable content");
}

#[tokio::test]
async fn links_to_targets_outside_the_token_paths_are_not_listed() {
    let app = TestApp::spawn().await;
    app.root().put_text("/me/target/a.md", "x").await;
    app.root().put_text("/conv/c1/t.md", "x").await;
    link_folder(&app, "/me/in", "/me/target").await;
    link_folder(&app, "/me/out", "/conv/c1").await;

    let restricted = Caller {
        tenant: app.tenant.clone(),
        principal: "alice".into(),
        groups: Vec::new(),
        scopes: Scopes::parse("fs:read"),
        paths: Some(vec![FsPath::parse("/me").unwrap()]),
        root: false,
    };
    let query = ListQuery { path: "/me".into(), cursor: None, limit: None };
    let Json(listing) = browse::list(State(app.state.clone()), restricted, Query(query)).await.unwrap();
    assert_eq!(names(&listing), vec!["in", "target"]);
}

#[tokio::test]
async fn stat_reports_files_implicit_folders_and_missing_paths() {
    let app = TestApp::spawn().await;
    app.root().put_text("/s/f.md", "abc").await;
    let stat = |path: &'static str| {
        let request = app.root().request(Method::GET, "/v1/stat").query(&[("path", path)]);
        async move { request.send().await.unwrap() }
    };
    let file: EntryMeta = stat("/s/f.md").await.json().await.unwrap();
    assert_eq!(file.size_bytes, Some(3));
    assert!(file.can_write);
    let folder: EntryMeta = stat("/s").await.json().await.unwrap();
    assert!(folder.implicit);
    assert_eq!(stat("/nope").await.status(), 404);
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test browse`
Expected: failures with 404 (routes missing).

- [ ] **Step 3: Implement `store/listing.rs`**

```rust
use std::collections::BTreeSet;

use mindmount_proto::path::FsPath;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::AppResult;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ListedChild {
    pub name: String,
    /// `None` for an implicit folder (only deeper rows exist).
    pub explicit_kind: Option<String>,
}

/// Index skip-scan, one probe per child. `$5` is the folder's child prefix ("/" or "/p/").
pub const LIST_CHILDREN_SQL: &str = r#"
WITH RECURSIVE walk (child, explicit_kind, next_lo, n) AS (
    SELECT s.child, s.explicit_kind, s.next_lo, 1
    FROM (SELECT c.path, c.kind FROM nodes c
          WHERE c.tenant_id = $1 AND c.path > $2 AND c.path < $3
            AND ($4::uuid[] IS NULL OR c.acl_node_id = ANY($4))
          ORDER BY c.path LIMIT 1) f
    CROSS JOIN LATERAL (
        SELECT split_part(substr(f.path, length($5) + 1), '/', 1) COLLATE "C" AS child,
               CASE WHEN strpos(substr(f.path, length($5) + 1), '/') > 0 THEN NULL ELSE f.kind END AS explicit_kind,
               (CASE WHEN strpos(substr(f.path, length($5) + 1), '/') > 0
                     THEN $5 || split_part(substr(f.path, length($5) + 1), '/', 1) || '0'
                     ELSE f.path || chr(1) END) COLLATE "C" AS next_lo
    ) s
  UNION ALL
    SELECT s.child, s.explicit_kind, s.next_lo, w.n + 1
    FROM walk w
    CROSS JOIN LATERAL (SELECT c.path, c.kind FROM nodes c
          WHERE c.tenant_id = $1 AND c.path >= w.next_lo AND c.path < $3
            AND ($4::uuid[] IS NULL OR c.acl_node_id = ANY($4))
          ORDER BY c.path LIMIT 1 OFFSET 0) f
    CROSS JOIN LATERAL (
        SELECT split_part(substr(f.path, length($5) + 1), '/', 1) COLLATE "C" AS child,
               CASE WHEN strpos(substr(f.path, length($5) + 1), '/') > 0 THEN NULL ELSE f.kind END AS explicit_kind,
               (CASE WHEN strpos(substr(f.path, length($5) + 1), '/') > 0
                     THEN $5 || split_part(substr(f.path, length($5) + 1), '/', 1) || '0'
                     ELSE f.path || chr(1) END) COLLATE "C" AS next_lo
    ) s
    WHERE w.n < $6
)
SELECT child AS name, explicit_kind FROM (
    SELECT DISTINCT ON (child) child, explicit_kind FROM walk
    WHERE $7::text IS NULL OR child > $7
    ORDER BY child, explicit_kind NULLS LAST
) d
ORDER BY child
LIMIT $8
"#;

pub async fn list_children(
    conn: &mut PgConnection,
    tenant: Uuid,
    folder: &FsPath,
    readable: Option<&[Uuid]>,
    after: Option<&str>,
    limit: usize,
) -> AppResult<Vec<ListedChild>> {
    let prefix = folder.child_prefix();
    let (lo, hi) = folder.descendant_bounds();
    let lower_exclusive = match after {
        Some(name) => format!("{prefix}{name}"),
        None => lo,
    };
    let max_steps = (2 * limit + 2) as i64;
    let walked: Vec<ListedChild> = sqlx::query_as(LIST_CHILDREN_SQL)
        .bind(tenant)
        .bind(lower_exclusive)
        .bind(hi)
        .bind(readable)
        .bind(&prefix)
        .bind(max_steps)
        .bind(after)
        .bind((limit + 1) as i64)
        .fetch_all(&mut *conn)
        .await?;

    let candidates = displaced_folder_candidates(&walked, after);
    let found = existing_folders(conn, tenant, folder, readable, &candidates).await?;
    let mut children = walked;
    children.extend(found.into_iter().map(|name| ListedChild { name, explicit_kind: None }));
    children.sort_by(|a, b| a.name.cmp(&b.name));
    children.truncate(limit + 1);
    Ok(children)
}

/// The walk follows path order, but children are listed by name. A folder `notes` sorts
/// first by name, yet its rows (`notes/…`) sort after `notes-old.md` and `notes.md`, because
/// every byte below `/` (space, `!`, `-`, `.`, …) sorts before `/`. When the walk stops
/// before reaching `notes/`, the folder would be skipped for good: the next page starts
/// after a cursor that is already past `notes`.
///
/// Only such folders can be missed. Take a folder F that is not a prefix of a walked name N
/// but sorts before N: they differ at a byte inside F, so `F/…` also sorts before N, and the
/// walk already passed it. So the candidates are the proper prefixes of walked names that are
/// followed by a byte below `/`.
fn displaced_folder_candidates(walked: &[ListedChild], after: Option<&str>) -> Vec<String> {
    let walked_names: BTreeSet<&str> = walked.iter().map(|child| child.name.as_str()).collect();
    let mut candidates = BTreeSet::new();
    for child in walked {
        for (index, byte) in child.name.bytes().enumerate().skip(1) {
            if byte >= b'/' {
                continue;
            }
            // `byte` is ASCII, so `index` is a char boundary.
            let prefix = &child.name[..index];
            let after_cursor = after.is_none_or(|cursor| prefix > cursor);
            if after_cursor && !walked_names.contains(prefix) {
                candidates.insert(prefix.to_owned());
            }
        }
    }
    candidates.into_iter().collect()
}

/// One batched probe: which candidate names have at least one readable row below them.
/// Bounds are passed as arrays, never computed inline (the RLS index rule).
pub const EXISTING_FOLDERS_SQL: &str = "
SELECT c.name FROM unnest($2::text[], $3::text[], $4::text[]) AS c (name, lo, hi)
WHERE EXISTS (SELECT 1 FROM nodes n
              WHERE n.tenant_id = $1 AND n.path > c.lo AND n.path < c.hi
                AND ($5::uuid[] IS NULL OR n.acl_node_id = ANY($5)))";

async fn existing_folders(
    conn: &mut PgConnection,
    tenant: Uuid,
    folder: &FsPath,
    readable: Option<&[Uuid]>,
    candidates: &[String],
) -> AppResult<Vec<String>> {
    let mut names = Vec::new();
    let mut lows = Vec::new();
    let mut highs = Vec::new();
    for name in candidates {
        // A prefix that is not a valid segment (for example ".") cannot be a folder.
        let Ok(child) = folder.join(name) else { continue };
        let (lo, hi) = child.descendant_bounds();
        names.push(name.clone());
        lows.push(lo);
        highs.push(hi);
    }
    if names.is_empty() {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_scalar(EXISTING_FOLDERS_SQL)
        .bind(tenant)
        .bind(&names)
        .bind(&lows)
        .bind(&highs)
        .bind(readable)
        .fetch_all(&mut *conn)
        .await?)
}

pub async fn has_readable_descendant(
    conn: &mut PgConnection,
    tenant: Uuid,
    folder: &FsPath,
    readable: Option<&[Uuid]>,
) -> AppResult<bool> {
    let (lo, hi) = folder.descendant_bounds();
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM nodes WHERE tenant_id = $1 AND path > $2 AND path < $3
                        AND ($4::uuid[] IS NULL OR acl_node_id = ANY($4)))",
    )
    .bind(tenant)
    .bind(lo)
    .bind(hi)
    .bind(readable)
    .fetch_one(&mut *conn)
    .await?)
}
```

- [ ] **Step 4: Implement `api/browse.rs`**

```rust
use std::collections::HashMap;

use mindmount_proto::path::FsPath;
use mindmount_proto::types::{EntryMeta, ListResponse};
use axum::Json;
use axum::extract::{Query, State};
use serde::Deserialize;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::app::AppState;
use crate::auth::Caller;
use crate::error::{AppError, AppResult};
use crate::store::access::{Need, carrier_perm, check, check_traversed_links, paths_allow, readable_carrier_ids};
use crate::store::listing::{has_readable_descendant, list_children};
use crate::store::node::{NODE_COLUMNS, NODE_FROM, NodeRow};
use crate::store::resolver::{FollowFinal, Resolved, resolve};

const DEFAULT_LIST_LIMIT: usize = 100;

#[derive(Deserialize)]
pub struct StatQuery {
    pub path: String,
}

#[derive(Deserialize)]
pub struct ListQuery {
    pub path: String,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

fn parse(raw: &str) -> AppResult<FsPath> {
    FsPath::parse(raw).map_err(AppError::invalid_path)
}

/// Readable when the caller can read the path's carrier, or when something under it is
/// readable (folders on the way to shared content). Returns whether the folder itself is writable.
/// Links on the way are checked first: the descendant fallback must not make a hidden link usable.
async fn folder_visibility(
    conn: &mut PgConnection,
    tenant: Uuid,
    caller: &Caller,
    resolved: &Resolved,
    readable: Option<&[Uuid]>,
) -> AppResult<bool> {
    check_traversed_links(conn, tenant, caller, resolved).await?;
    match check(conn, tenant, caller, resolved, Need::Read).await {
        Ok(perm) => Ok(perm.write),
        Err(error) if error.code == mindmount_proto::error::ErrorCode::NotFound => {
            if has_readable_descendant(conn, tenant, &resolved.physical, readable).await? {
                Ok(false)
            } else {
                Err(error)
            }
        }
        Err(error) => Err(error),
    }
}

pub async fn stat(State(state): State<AppState>, caller: Caller, Query(query): Query<StatQuery>) -> AppResult<Json<EntryMeta>> {
    caller.require_read()?;
    let path = parse(&query.path)?;
    let tenant = state.tenant_id(&caller).await?;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(&mut tx, tenant, &path, FollowFinal::Yes, state.config.limits.max_link_hops).await?;
    if !paths_allow(&caller, &[&resolved.requested, &resolved.physical]) {
        return Err(AppError::forbidden("path is outside the token's allowed paths"));
    }
    let readable = readable_carrier_ids(&mut tx, tenant, &caller).await?;
    if let Some(node) = &resolved.node {
        let perm = check(&mut tx, tenant, &caller, &resolved, Need::Read).await?;
        return Ok(Json(node.to_entry(&path, perm.write)));
    }
    let can_write = folder_visibility(&mut tx, tenant, &caller, &resolved, readable.as_deref()).await?;
    if !has_readable_descendant(&mut tx, tenant, &resolved.physical, readable.as_deref()).await? {
        return Err(AppError::not_found(&path));
    }
    Ok(Json(EntryMeta::implicit_dir(path, can_write)))
}

pub async fn list(State(state): State<AppState>, caller: Caller, Query(query): Query<ListQuery>) -> AppResult<Json<ListResponse>> {
    caller.require_read()?;
    let path = parse(&query.path)?;
    let limit = query.limit.unwrap_or(DEFAULT_LIST_LIMIT).clamp(1, state.config.limits.list_max);
    let tenant = state.tenant_id(&caller).await?;
    let mut tx = state.db.tenant_read_tx(tenant).await?;
    let resolved = resolve(&mut tx, tenant, &path, FollowFinal::Yes, state.config.limits.max_link_hops).await?;
    if !paths_allow(&caller, &[&resolved.requested, &resolved.physical]) {
        return Err(AppError::forbidden("path is outside the token's allowed paths"));
    }
    if let Some(file) = resolved.node.as_ref().filter(|n| n.kind == "file") {
        return Err(AppError::not_a_directory(&path).obstructed_by(file.acl_node_id));
    }
    let readable = readable_carrier_ids(&mut tx, tenant, &caller).await?;
    let folder_writable = folder_visibility(&mut tx, tenant, &caller, &resolved, readable.as_deref()).await?;

    let mut children = list_children(&mut tx, tenant, &resolved.physical, readable.as_deref(), query.cursor.as_deref(), limit).await?;
    let has_more = children.len() > limit;
    children.truncate(limit);

    let explicit_paths: Vec<String> = children
        .iter()
        .filter(|c| c.explicit_kind.is_some())
        .map(|c| format!("{}{}", resolved.physical.child_prefix(), c.name))
        .collect();
    let rows: Vec<NodeRow> = sqlx::query_as(&format!(
        "SELECT {NODE_COLUMNS} FROM {NODE_FROM} WHERE n.tenant_id = $1 AND n.path = ANY($2)"
    ))
    .bind(tenant)
    .bind(&explicit_paths)
    .fetch_all(&mut *tx)
    .await?;
    let rows: HashMap<String, NodeRow> = rows.into_iter().map(|r| (r.path.rsplit('/').next().unwrap_or("").to_owned(), r)).collect();

    let target_ids: Vec<Uuid> = rows.values().filter_map(|r| r.target_id).collect();
    let target_carriers: HashMap<Uuid, Uuid> = sqlx::query_as::<_, (Uuid, Uuid)>(
        "SELECT id, acl_node_id FROM nodes WHERE tenant_id = $1 AND id = ANY($2)",
    )
    .bind(tenant)
    .bind(&target_ids)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();

    let mut writable_cache: HashMap<Uuid, bool> = HashMap::new();
    let mut entries = Vec::with_capacity(children.len());
    for child in &children {
        let shown = path.join(&child.name).map_err(AppError::invalid_path)?;
        let Some(row) = rows.get(&child.name) else {
            entries.push(EntryMeta::implicit_dir(shown, folder_writable));
            continue;
        };
        let effective_carrier = match row.target_id {
            Some(target) => {
                let target_path = row.target_path.as_deref().and_then(|t| FsPath::parse(t).ok());
                if !target_path.is_some_and(|t| paths_allow(&caller, &[&t])) {
                    continue;
                }
                let Some(carrier) = target_carriers.get(&target) else { continue };
                let target_readable = readable.as_ref().is_none_or(|ids| ids.contains(carrier));
                if !target_readable {
                    continue;
                }
                *carrier
            }
            None => row.acl_node_id,
        };
        let can_write = match writable_cache.get(&effective_carrier) {
            Some(&w) => w,
            None => {
                let w = carrier_perm(&mut tx, tenant, &caller, effective_carrier).await?.write;
                writable_cache.insert(effective_carrier, w);
                w
            }
        };
        entries.push(row.to_entry(&shown, can_write));
    }
    tx.commit().await?;
    let next_cursor = has_more.then(|| children.last().map(|c| c.name.clone())).flatten();
    Ok(Json(ListResponse { entries, next_cursor }))
}
```

The `name` used as a `HashMap` key is the last path segment; explicit rows all sit directly
under the listed folder, so names are unique.

A link is listed only when its target is inside the token's `paths` as well as readable:
its `link_target` would otherwise reveal a path the token may not see.

- [ ] **Step 5: Route stat and list**

In `src/api/mod.rs` add `pub mod browse;` and two routes:

```rust
Router::new()
    .route("/v1/files/{*path}", get(files::get_file).head(files::head_file).put(files::put_file))
    .route("/v1/stat", get(browse::stat))
    .route("/v1/list", get(browse::list))
```

Add `pub mod listing;` to `src/store/mod.rs`.

- [ ] **Step 6: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test browse`
Expected: 9 tests pass.

- [ ] **Step 7: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): stat and skip-scan listing with ACL, links, and cursors

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 16: `DELETE /v1/files/{*path}`

**Files:**
- Modify: `src/store/files.rs` (add `delete_file`), `src/api/files.rs` (add `delete_file_handler`), `src/api/mod.rs` (route)
- Create: `crates/mindmount-server/tests/files_delete.rs`

**Interfaces:**
- Consumes: `resolve_and_lock`, `check`, `record_change`, `Precondition`.
- Produces:
  - `store::files::delete_file(state, tenant, caller, request, path: &FsPath, precondition: Precondition) -> AppResult<()>`
  - `DELETE /v1/files/{*path}` returns `204`.
- Rules:
  - The path itself must be a file. A link at the path gives `invalid_request` ("use DELETE /v1/links"). An anchor gives `is_a_directory`.
  - Links targeting the file are removed by the cascade, and each gets an `unlink` audit row.

- [ ] **Step 1: Write the failing tests**

`tests/files_delete.rs`:

```rust
mod common;

use common::{Actor, TestApp};
use reqwest::Method;

async fn count(app: &TestApp, sql: &str) -> i64 {
    let tenant = app.tenant_uuid().await;
    let mut tx = app.state.db.tenant_tx(tenant).await.unwrap();
    sqlx::query_scalar(sql).fetch_one(&mut *tx).await.unwrap()
}

#[tokio::test]
async fn deletes_a_file_and_audits_it() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a.md", "x").await;
    assert_eq!(app.root().delete_file("/a.md").await.status(), 204);
    assert_eq!(app.root().get_file("/a.md").await.status(), 404);
    assert_eq!(count(&app, "SELECT count(*) FROM changes WHERE op = 'delete' AND content_sha256 IS NOT NULL").await, 1);
}

#[tokio::test]
async fn stale_if_match_is_rejected() {
    let app = TestApp::spawn().await;
    app.root().put_text("/a.md", "x").await;
    let response = app
        .root()
        .request(Method::DELETE, &Actor::file_url("/a.md"))
        .header("if-match", format!("\"{}:5\"", uuid::Uuid::new_v4()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 412);
}

#[tokio::test]
async fn folders_links_and_permissions() {
    let app = TestApp::spawn().await;
    app.make_carrier("/dir", &[("tenant", "*", true, true)]).await;
    assert_eq!(app.root().delete_file("/dir").await.status(), 409);

    app.root().put_text("/real.md", "x").await;
    app.owner_sql(
        "INSERT INTO nodes (tenant_id, path, kind, target_id, traverse, acl_node_id, created_by, modified_by)
         SELECT $1, '/alias.md', 'link', (SELECT id FROM nodes WHERE tenant_id = $1 AND path = '/real.md'), false,
                acl_node_id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'",
    )
    .await;
    assert_eq!(app.root().delete_file("/alias.md").await.status(), 400);

    assert_eq!(app.user("alice").scope("fs:read").delete_file("/real.md").await.status(), 403);
    assert_eq!(app.root().delete_file("/real.md").await.status(), 204);
    assert_eq!(count(&app, "SELECT count(*) FROM nodes WHERE path = '/alias.md'").await, 0);
    assert_eq!(count(&app, "SELECT count(*) FROM changes WHERE op = 'unlink' AND path = '/alias.md'").await, 1);
}

#[tokio::test]
async fn deleting_through_a_folder_link_removes_the_target_file() {
    let app = TestApp::spawn().await;
    app.root().put_text("/conv/c1/t.md", "x").await;
    app.make_carrier("/conv/c1", &[("tenant", "*", true, true)]).await;
    app.owner_sql(
        "INSERT INTO nodes (tenant_id, path, kind, target_id, traverse, acl_node_id, created_by, modified_by)
         SELECT $1, '/me/c1', 'link', (SELECT id FROM nodes WHERE tenant_id = $1 AND path = '/conv/c1'), true,
                acl_node_id, 't', 't' FROM nodes WHERE tenant_id = $1 AND path = '/'",
    )
    .await;
    assert_eq!(app.root().delete_file("/me/c1/t.md").await.status(), 204);
    assert_eq!(count(&app, "SELECT count(*) FROM nodes WHERE path = '/conv/c1/t.md'").await, 0);
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p mindmount-server --test files_delete`
Expected: failures with 405 (no DELETE route).

- [ ] **Step 3: Implement `delete_file` in `store/files.rs`**

```rust
#[derive(sqlx::FromRow)]
struct LinkToFile {
    id: Uuid,
    path: String,
    acl_node_id: Uuid,
}

pub async fn delete_file(
    state: &AppState,
    tenant: Uuid,
    caller: &Caller,
    request: &RequestContext,
    path: &FsPath,
    precondition: Precondition,
) -> AppResult<()> {
    let max_hops = state.config.limits.max_link_hops;
    for _ in 0..MAX_RESOLVE_RETRIES {
        let mut tx = state.db.tenant_tx(tenant).await?;
        let Some(resolved) = resolve_and_lock(&mut tx, tenant, path, FollowFinal::No, max_hops).await? else {
            tx.rollback().await?;
            continue;
        };
        check(&mut tx, tenant, caller, &resolved, Need::Write).await?;
        let node = resolved.node.clone().ok_or_else(|| AppError::not_found(path))?;
        match node.kind.as_str() {
            "link" => return Err(AppError::invalid_request("path is a link; use DELETE /v1/links")),
            "dir" => return Err(AppError::is_a_directory(path)),
            _ => {}
        }
        let version = locked_version(&mut tx, tenant, node.id).await?;
        check_precondition(precondition, Some((node.id, version)))?;

        let links: Vec<LinkToFile> =
            sqlx::query_as("SELECT id, path, acl_node_id FROM nodes WHERE tenant_id = $1 AND target_id = $2")
                .bind(tenant)
                .bind(node.id)
                .fetch_all(&mut *tx)
                .await?;
        sqlx::query("DELETE FROM nodes WHERE tenant_id = $1 AND id = $2")
            .bind(tenant)
            .bind(node.id)
            .execute(&mut *tx)
            .await?;
        record_change(
            &mut tx,
            tenant,
            request,
            &ChangeRecord {
                node_id: node.id,
                op: ChangeOp::Delete,
                path: &resolved.physical,
                old_path: None,
                acl_node_id: node.acl_node_id,
                old_acl_node_id: None,
                content_sha256: node.content_sha256.as_deref(),
                size_bytes: node.size_bytes,
            },
        )
        .await?;
        for link in &links {
            let link_path = FsPath::parse(&link.path).map_err(AppError::invalid_path)?;
            record_change(
                &mut tx,
                tenant,
                request,
                &ChangeRecord {
                    node_id: link.id,
                    op: ChangeOp::Unlink,
                    path: &link_path,
                    old_path: None,
                    acl_node_id: link.acl_node_id,
                    old_acl_node_id: None,
                    content_sha256: None,
                    size_bytes: None,
                },
            )
            .await?;
        }
        tx.commit().await?;
        return Ok(());
    }
    Err(AppError::unavailable("the path kept changing during the delete; retry"))
}
```

`FollowFinal::No` makes the resolver return a link row at the path itself, instead of following it, so a file link can be refused here.

- [ ] **Step 4: Add the handler and route**

In `src/api/files.rs`:

```rust
use crate::store::files::delete_file;

pub async fn delete_file_handler(
    State(state): State<AppState>,
    caller: Caller,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> AppResult<StatusCode> {
    caller.require_write()?;
    let path = path_from_uri(&uri)?;
    let context = json_header(&headers, CONTEXT_HEADER, state.config.limits.context_header_max_bytes)?;
    let tenant = state.tenant_id(&caller).await?;
    let request = RequestContext::new(&caller, context);
    delete_file(&state, tenant, &caller, &request, &path, precondition(&headers)?).await?;
    Ok(StatusCode::NO_CONTENT)
}
```

Route in `src/api/mod.rs`:

```rust
.route(
    "/v1/files/{*path}",
    get(files::get_file).head(files::head_file).put(files::put_file).delete(files::delete_file_handler),
)
```

- [ ] **Step 5: Run the tests to verify they pass**

Run: `cargo test -p mindmount-server --test files_delete`
Expected: 4 tests pass.

- [ ] **Step 6: Run the whole suite**

Run: `cargo fmt --all --check && cargo clippy --all-targets -- -D warnings && cargo test`
Expected: formatting clean, no clippy warnings, every test passes (the 1 GiB test stays ignored).

- [ ] **Step 7: Commit**

```bash
git add apps/mindmount
git commit -m "feat(mindmount): DELETE files with unlink auditing

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

## Plan 1 Done When

- `cargo test` passes in `apps/mindmount`. Every test listed above is green, and the 1 GiB test passes with `--ignored`.
- `docker compose up` in `apps/mindmount` starts Postgres, s3mock, and `mindmount` (open mode). Then:
  - `curl -T README.md localhost:7070/v1/files/docs/readme.md` returns `201`;
  - `curl localhost:7070/v1/files/docs/readme.md` returns the content;
  - `curl 'localhost:7070/v1/list?path=/docs'` lists it.
- Plans 2 and 3 build on these interfaces:
  - `resolve`, `resolve_and_lock`, `check`, `check_traversed_links`, `readable_carrier_ids`;
  - `Db::tenant_read_tx`, `AppError::obstructed_by`, `path_from_uri`;
  - `record_change`, `record_snapshot`, `claim_blob`;
  - `commit_write`, `list_children`;
  - `AppState`, `TestApp`.

