# Small files in Postgres, whatever their content: design

**Status:** design approved by the owner in a brainstorming session, 2026-11-11; implemented
2026-11-12 (plan `docs/plans/2026-11-12-small-files-in-postgres.md`, PR #39).
**Source:** GitHub issue [#37](https://github.com/ventos-ai/agent-fs/issues/37). This copy uses
the mindmount names and Postgres 17, the minimum since #38.
**Initiative:** `docs/product/initiatives/11-small-files-in-postgres.md`.

## Goal

Store every small file in Postgres, binary or text, so that agent workloads with many small
binary files (`.pyc`, native `.node` modules, images, git loose objects) stop paying one object
storage (S3) round trip per file. Server grep keeps working on text files exactly as today, and
the design leaves a clear place for searching text extracted from binary documents later.

## Context

How it works today (`main`):

- A file is stored in Postgres (`nodes.content`, `TEXT`) when its body ends within the tenant
  setting `inline_text_max_bytes` (default 256 KiB, server ceiling `max_inline_text_setting`,
  1 MiB) **and** it is UTF-8 without a NUL byte (`crates/mindmount-server/src/ingest.rs`,
  `ingest`). Everything else goes to S3.
- So **every binary file goes to S3, however small.** Each small binary write is a multipart
  upload, and each read is an S3 `GET` streamed through the server.
- Old versions (`snapshots.content`) follow the same rule.
- Server grep reads only `nodes.content`. It pre-filters candidates in SQL with `LIKE` (and
  `lower()` for case-insensitive searches) on the `TEXT` column, and counts files in S3 as
  `skipped_blob_files` without reading them (`store/search/grep.rs`).

File sizes measured on the dev box (count of files, then share of bytes):

| Sample | Files | ≤ 64 KiB | ≤ 256 KiB |
|---|---|---|---|
| Global npm packages | 1,980 | 98.9% (80% of bytes) | 99.9% (96% of bytes) |
| An npx `node_modules` | 580 | 98.6% (63%) | 99.5% (73%) |
| Git loose objects (this repo) | 2,025 | 99.0% | – |
| Cargo crate sources | 31,996 | 95.8% (41%) | 99.3% (66%) |

The 256 KiB default keeps 99%+ of files out of S3.

## Decisions

| # | Decision | Reason |
|---|---|---|
| 1 | One size limit for all content, text and binary: default 256 KiB, tenant ceiling 1 MiB. Both stay configurable (operator default and ceiling, tenant setting). | The same rule as text today. The owner may lower the defaults later; no design depends on the values. |
| 2 | No per-tenant byte cap on Postgres content. | Growth is bounded by the per-file limit and version retention. A cap needs a counter on every write; the paid edition's quota hook (Launch initiative) is the place for it. |
| 3 | No measurement gate. The speed benchmark measures before and after. | Owner's call. |
| 4 | One `BYTEA` column with `COMPRESSION lz4`, plus a `content_is_text` flag (option A). | One storage path. Grep keeps its SQL pre-filter and speed. Rejected: two columns (`TEXT` + `BYTEA`: two storage paths, three-way checks on every read); `BYTEA` without a flag (case-insensitive grep loses its SQL pre-filter and would fetch binaries only to discard them). |
| 5 | Postgres compresses (TOAST, lz4); the server does not. | lz4 is several times faster than the default `pglz` at a similar ratio, and gives up cheaply on already-compressed data. Compressing in the server would break grep's SQL pre-filter. Postgres 17+ (our minimum) supports lz4 in the official images, RDS and Cloud SQL. |
| 6 | Server grep never searches binary files. | Same as ripgrep and `grep -rI`, which agent tools use. A full GNU-style search stays possible through the mount. |
| 7 | What grep can search is one named SQL expression. | Text extracted from documents (docx, PDF) later plugs in there, without changing grep's matching, paging or response. |
| 8 | Clean break on names, no backfill. | Pre-release: no compatibility code, no installs to migrate. |

## Design

### 1. Schema (new migration, next free number)

On `nodes` and `snapshots`:

```sql
ALTER TABLE nodes
    ALTER COLUMN content TYPE BYTEA USING convert_to(content, 'UTF8'),
    ALTER COLUMN content SET COMPRESSION lz4,
    ADD COLUMN content_is_text BOOLEAN;
UPDATE nodes SET content_is_text = true WHERE content IS NOT NULL;
-- the same for snapshots
```

New `CHECK` rule on both tables: `(content IS NULL) = (content_is_text IS NULL)`. The existing
rules stay: a file has exactly one of `content` or `blob_sha256`; links and folders have neither.
No index changes (`nodes_path` does not include `content`).

The migration fails on a Postgres built without lz4 (`compression method lz4 not supported`).
The server design spec states the requirement.

### 2. Upload rule (`ingest.rs`)

- A body that ends within the limit is stored in Postgres, whatever its content.
- `content_is_text` = valid UTF-8 and no NUL byte, tested once on the buffered bytes. An empty
  body is text.
- A body over the limit goes to S3, as today.
- `Stored::Inline(String)` becomes `Stored::Inline { bytes: Bytes, is_text: bool }`.
- Memory is unchanged: the server already buffers up to the limit per upload.

### 3. Settings (clean break)

| Today | After |
|---|---|
| `inline_text_max_bytes` (tenant setting and operator default) | `inline_max_bytes` |
| `max_inline_text_setting` (operator ceiling) | `max_inline_setting` |

Values stay 256 KiB and 1 MiB. The tenant settings API, `TenantSettings` in `mindmount-proto`,
`config.rs`, `tenancy.rs`, `store/settings.rs`, the environment variables and
`mindmount.example.toml` use the new names. A changed limit applies to new writes only.

### 4. Request paths

Every path that reads or writes Postgres content moves from `String` to bytes plus the flag.

| Path | Behaviour |
|---|---|
| Read (`GET`, ranges, `HEAD`) | Content in Postgres is served from the row; a range is a byte slice. A small binary file no longer costs an S3 `GET`. `?redirect=presigned` serves Postgres content directly, as it does for text today. |
| Append | Current bytes plus new bytes go through the upload rule. Past the limit the file moves to S3, as text does today. |
| Edit | Text only. `read_text` reads `content, content_is_text`; a row with `content_is_text = false` gets the error a binary S3 file gets today, "file is not UTF-8 text". |
| Batch write (`POST /v1/write-batch`) | Stays text-only (its JSON `content` is a string). Rows are saved with `content_is_text = true`. Binary batch items belong to the batch-write work in the speed initiative. |
| Versions (`snapshots`, `store/audit.rs`, `store/history.rs`) | A version copies `content` and `content_is_text`; restore writes both back; reading a version serves bytes. |
| Audit log (`changes`) | Unchanged: hash and size only. |
| Clients (CLI, mount, HTTP client) | No change; the wire format is the same, apart from the grep field below. |
| Existing small binary files in S3 | Stay in S3 until the next write. No backfill. |

### 5. Grep (`store/search/grep.rs`)

- A named SQL fragment, `SEARCHABLE_TEXT_SQL`, with a doc comment, defines "the text grep can
  search for this file":
  `CASE WHEN content_is_text THEN convert_from(content, 'UTF8') END`.
  `convert_from` cannot fail: the upload rule checked the bytes.
- The page query computes it once per row through a `LATERAL` subquery, so the `LIKE`
  pre-filter and the selected column do not decompress the value twice. The `LIKE` /
  `lower(translate(…))` pre-filter and the Rust matching are unchanged, reading this column.
- A row where the fragment is `NULL` (a small binary file, or any file in S3) is counted and
  never read.
- `skipped_blob_files` becomes `skipped_files` in `mindmount-proto` (`api.rs`), the server, the
  OpenAPI document and the CLI summary line (`commands/search.rs`).
- A page stays bounded: 32 files of at most the limit each, and only text rows carry content.

**Future extraction (not built here).** Text extracted from documents must not depend on where
the document's bytes are stored (a 3 MB docx is in S3, a 40 KB one in Postgres). It would live
in its own table keyed by node and the `content_sha256` it was extracted from, filled by a
background job. `SEARCHABLE_TEXT_SQL` would become "the extracted text if present, else the
content when `content_is_text`". A match in `report.docx` returns that path with lines of the
extracted text.

## Error handling

| Case | Result |
|---|---|
| Edit of a small binary file | `400`, "file is not UTF-8 text" (same as a binary S3 file today) |
| Tenant sets `inline_max_bytes` above `max_inline_setting` | `400`, "inline_max_bytes must be at most …" |
| `content_is_text = true` row whose bytes are not UTF-8 (broken invariant; only the upload rule sets the flag) | Grep: `convert_from` fails the query, the request returns `500`. Edit: `500`. Never a panic. |
| Postgres without lz4 | `migrate` fails with Postgres' own message (`compression method lz4 not supported`) |

## Testing

**Unit (`ingest.rs`, no Docker):** a small body with NUL bytes is stored in Postgres with
`is_text = false`; small UTF-8 with `is_text = true`; invalid UTF-8 without NUL with
`is_text = false`; an empty body as text; a body one byte over the limit goes to S3.

**Integration (`mindmount-server` `tests/it`, existing modules):**

- `PUT` a small binary file; `GET` returns the same bytes with `200`; a range read returns the
  right slice; `?redirect=presigned` serves it directly.
- Append to a small binary file stays in Postgres under the limit and moves to S3 past it.
- `edit` on a small binary file returns "file is not UTF-8 text".
- Grep skips a small binary file containing the pattern and counts it in `skipped_files`; text
  files still match, case-sensitive and `-i`.
- A version of a small binary file restores to the same bytes and `content_sha256`.
- Settings validation uses the new names and the 1 MiB ceiling.
- The `CHECK` rule refuses `content` without `content_is_text`, and the reverse.

**Other binaries:** `cargo test -p mindmount-server --test query_plans` (the grep query still
uses the `(tenant_id, path)` index); `--test openapi` (the `skipped_files` rename);
`mindmount-cli` and `mindmount-client` `it` binaries.

**Mount:** behaviour unchanged, no new tests; `linux-check.sh` and `mount-e2e/run.sh` run once
before the PR.

## Docs

- `docs/specs/2026-10-23-mindmount-server-design.md`: storage section (small files of any
  content in Postgres, lz4, the flag) and the Postgres requirement (17+, built with lz4).
- `README.md`: tenant settings names and meaning.
- `mindmount.example.toml`: the renamed settings.
- Operator note: suggest `wal_compression = lz4` (compresses full-page images in the
  write-ahead log; Postgres setting, not ours).
- `docs/product/initiatives/11-small-files-in-postgres.md`: marked as specified, linking this
  issue.

## Non-goals

- Searching binary files in server grep, or extracting text from documents (see "Future
  extraction").
- A per-tenant byte cap on Postgres content.
- Moving existing small binary files from S3 to Postgres.
- Binary items in `write-batch`.
- Compression in the server.
- Changes to the mount or the wire format beyond the `skipped_files` rename.

## Done when

- A binary file at or under the tenant limit is stored in Postgres and reads back byte for
  byte, including ranges and versions.
- Grep results on text files are unchanged; small binary files are counted in `skipped_files`.
- No code, config or doc refers to `inline_text_max_bytes`, `max_inline_text_setting` or
  `skipped_blob_files`.
- `cargo test --workspace`, `query_plans`, `linux-check.sh` and the mount e2e pass.

