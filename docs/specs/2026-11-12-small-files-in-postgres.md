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
| 4 | Two columns on `nodes`, both `COMPRESSION lz4`: `content_text` (`TEXT`, the file's searchable text) and `content_bytes` (`BYTEA`, the original bytes of a small binary file). `snapshots` keeps one `content BYTEA` column with the original bytes. *Changed by the owner on 2026-11-12 (option A, one `BYTEA` column plus a text flag, replaced).* | A file can later have both: the original bytes of a docx in `content_bytes` and its text turned into markdown in `content_text`, so grep finds it. Grep reads `content_text` directly: no conversion, and its SQL pre-filter stays. A version only needs its bytes; restore decides again whether they are text. |
| 5 | Postgres compresses (TOAST, lz4); the server does not. | lz4 is several times faster than the default `pglz` at a similar ratio, and gives up cheaply on already-compressed data. Compressing in the server would break grep's SQL pre-filter. Postgres 17+ (our minimum) supports lz4 in the official images, RDS and Cloud SQL. |
| 6 | Server grep never searches binary files. | Same as ripgrep and `grep -rI`, which agent tools use. A full GNU-style search stays possible through the mount. |
| 7 | What grep can search is one named SQL expression, the searchable text (`content_text`). | Text extracted from documents (docx, PDF) later lands in that column, without changing grep's matching, paging or response. |
| 8 | Clean break on names, no backfill. | Pre-release: no compatibility code, no installs to migrate. |

## Design

### 1. Schema (new migration, next free number)

```sql
ALTER TABLE nodes RENAME COLUMN content TO content_text;
ALTER TABLE nodes
    ALTER COLUMN content_text SET COMPRESSION lz4,
    ADD COLUMN content_bytes BYTEA COMPRESSION lz4;
ALTER TABLE snapshots
    ALTER COLUMN content TYPE BYTEA USING convert_to(content, 'UTF8'),
    ALTER COLUMN content SET COMPRESSION lz4;
-- SET COMPRESSION does not reach existing partitions: set it on each one (pg_inherits loop)
```

- `nodes.content_text`: the searchable text. Today the content of a small text file (valid
  UTF-8 without NUL); later also text extracted from a binary document.
- `nodes.content_bytes`: the original bytes of a small binary file.
- `snapshots.content`: the original bytes of a version kept in Postgres, text or binary. Its
  existing check stays: exactly one of `content` or `blob_sha256`.
- **Read rule:** a file's bytes are `content_bytes` if set, else the S3 blob if `blob_sha256` is
  set, else `content_text`.
- **Checks on `nodes`**, named (the unnamed checks of `0001` are replaced). The storage of a
  file is split so the extraction work drops one narrow check and the lasting guarantees
  stay:
  - `nodes_file_has_content` (lasting): a file has `content_bytes` or `blob_sha256`, not
    both, or `content_text` alone.
  - `nodes_text_content_matches_size` (lasting): when `content_text` is the content (neither
    `content_bytes` nor `blob_sha256`), its byte length equals `size_bytes`, so extracted
    text cannot pose as the content.
  - `nodes_file_text_is_alone` (dropped by the extraction work): `content_text` is never set
    beside `content_bytes` or `blob_sha256`.

  The read rule depends on the two lasting checks. `nodes_link_has_no_content` and
  `nodes_dir_has_no_content` (none of the three) and `nodes_file_shape`, `nodes_link_shape`,
  `nodes_dir_shape` keep the other rules each kind had.
- Existing rows are all text, so no data changes. No index changes (`nodes_path` does not
  include the content).

The migration fails on a Postgres built without lz4 (`compression method lz4 not supported`).
The server design spec states the requirement.

### 2. Upload rule (`ingest.rs`)

- A body that ends within the limit is stored in Postgres, whatever its content.
- Text (valid UTF-8 and no NUL byte, tested once on the buffered bytes) goes to
  `content_text`; anything else to `content_bytes`. An empty body is text.
- A body over the limit goes to S3, as today.
- `Stored::Inline(String)` becomes two variants, `Stored::Text(String)` and
  `Stored::Bytes(Bytes)`, built once by `Stored::inline` (the upload rule); the writer maps
  each to its column without checking again. Restore builds its variant with the same
  helper.
- A write that changes the file sets the other two storage columns to `NULL` in the same
  statement (text to binary clears `content_text`, binary to text clears `content_bytes`,
  either to S3 clears both). This also keeps future extracted text from going stale.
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

Every path that reads Postgres content follows the read rule; every write sets one storage
column and clears the other two.

| Path | Behaviour |
|---|---|
| Read (`GET`, ranges, `HEAD`) | Content in Postgres is served from the row; a range is a byte slice. A small binary file no longer costs an S3 `GET`. `?redirect=presigned` serves Postgres content directly, as it does for text today. |
| Append | Current bytes plus new bytes go through the upload rule. Past the limit the file moves to S3, as text does today. |
| Edit | Text only. `read_text` reads `content_bytes, content_text`; a row with `content_bytes` gets the error a binary S3 file gets today, "file is not UTF-8 text". |
| Batch write (`POST /v1/write-batch`) | Stays text-only (its JSON `content` is a string). Rows are saved in `content_text`, with `content_bytes` and `blob_sha256` `NULL`. Binary batch items belong to the batch-write work in the speed initiative. |
| Batch read (`POST /v1/read-batch`) | Returns `content` only for a file whose content is text by the read rule (`TEXT_CONTENT_SQL`: `content_text` when `content_bytes` and `blob_sha256` are both `NULL`), never searchable text beside other content; a small binary file answers like a file in S3, with its meta only. |
| Versions (`snapshots`, `store/audit.rs`, `store/history.rs`) | A version stores the bytes in `snapshots.content` (a text version stores its UTF-8 bytes); restore decides again with the upload rule whether they are text and writes `content_text` or `content_bytes`; reading a version serves bytes. |
| Audit log (`changes`) | Unchanged: hash and size only. |
| Clients (CLI, mount, HTTP client) | No change; the wire format is the same, apart from the grep field below. |
| Existing small binary files in S3 | Stay in S3 until the next write. No backfill. |

### 5. Grep (`store/search/grep.rs`)

- A named SQL fragment, `SEARCHABLE_TEXT_SQL`, with a doc comment, defines the searchable
  text, "the text grep searches for this file": `n.content_text`. No conversion is needed.
- The page query reads the fragment directly, with no subquery. The `LIKE` /
  `lower(translate(…))` pre-filter and the Rust matching are unchanged, reading this column.
- A row where the fragment is `NULL` (a small binary file, or any file in S3) is counted and
  never read.
- `skipped_blob_files` becomes `skipped_files` in `mindmount-proto` (`api.rs`), the server, the
  OpenAPI document and the CLI summary line (`commands/search.rs`).
- A page stays bounded: 32 files of at most the limit each, and only text rows carry content.

**Future extraction (not built here).** Text extracted from documents must not depend on where
the document's bytes are stored (a 3 MB docx is in S3, a 40 KB one in Postgres). A background
job writes it into `nodes.content_text`, only `WHERE content_sha256` still matches the content
it was extracted from, so a newer write is never overwritten with stale text. It drops
`nodes_file_text_is_alone` then, to allow `content_text` beside `content_bytes` or
`blob_sha256`; `nodes_file_has_content` and `nodes_text_content_matches_size` stay, and the
read rule keeps serving the original bytes. `SEARCHABLE_TEXT_SQL` does not
change. A match in `report.docx` returns that path with lines of the extracted text.

## Error handling

| Case | Result |
|---|---|
| Edit of a small binary file | `400`, "file is not UTF-8 text" (same as a binary S3 file today) |
| Tenant sets `inline_max_bytes` above `max_inline_setting` | `400`, "inline_max_bytes must be at most …" |
| Postgres without lz4 | `migrate` fails with Postgres' own message (`compression method lz4 not supported`) |

## Testing

**Unit (`ingest.rs`, no Docker):** a small body with NUL bytes is stored in Postgres as
binary; small UTF-8 as text; invalid UTF-8 without NUL as binary; an empty body as text; a
body one byte over the limit goes to S3.

**Integration (`mindmount-server` `tests/it`, existing modules):**

- `PUT` a small binary file; `GET` returns the same bytes with `200`; a range read returns the
  right slice; `?redirect=presigned` serves it directly.
- Append to a small binary file stays in Postgres under the limit and moves to S3 past it.
- `edit` on a small binary file returns "file is not UTF-8 text".
- Grep skips a small binary file containing the pattern and counts it in `skipped_files`; text
  files still match, case-sensitive and `-i`.
- A version of a small binary file restores to the same bytes and `content_sha256`, in
  `content_bytes`.
- The storage column follows each write: text to binary to text clears the other column each
  time.
- Read-batch leaves out binary content; an empty file is text.
- Settings validation uses the new names and the 1 MiB ceiling.
- The checks refuse a file with two of the three storage columns set (each pair) or none, a
  text-only file whose `size_bytes` differs from its text's byte length, and a link or anchor
  with `content_text` or `content_bytes`. `nodes.content_text`,
  `nodes.content_bytes` and `snapshots.content` are lz4 in every partition.

**Other binaries:** `cargo test -p mindmount-server --test query_plans` (the grep query still
uses the `(tenant_id, path)` index); `--test openapi` (the `skipped_files` rename);
`mindmount-cli` and `mindmount-client` `it` binaries.

**Mount:** behaviour unchanged, no new tests; `linux-check.sh` and `mount-e2e/run.sh` run once
before the PR.

## Docs

- `docs/specs/2026-10-23-mindmount-server-design.md`: storage section (small files of any
  content in Postgres, lz4, the two columns and the read rule) and the Postgres requirement
  (17+, built with lz4).
- `docs/glossary.md`: "Inline content", "Read rule", "Searchable text" and "Upload rule".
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

