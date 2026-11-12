> **Note (2026-11-12):** the owner replaced option A (one `BYTEA` column plus a text flag) with
> two columns on `nodes`, `content_text` and `content_bytes`. The current design is in
> `docs/specs/2026-11-12-small-files-in-postgres.md`; this plan is kept as a record.

# Small files in Postgres, whatever their content: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Store every file whose body ends within the tenant's inline limit in Postgres, binary or text, so small binary files stop costing one S3 round trip each; server grep keeps searching text files exactly as today.

**Architecture:**
- One migration turns `nodes.content` and `snapshots.content` into `BYTEA` with `COMPRESSION lz4` and adds a `content_is_text` flag, with a `CHECK` that the two are both set or both `NULL`. Postgres compresses (TOAST); the server does not.
- The upload rule (`ingest`) decides once: within the limit goes to Postgres, `content_is_text` = valid UTF-8 without a NUL byte. Every path that reads or writes Postgres content carries bytes plus the flag.
- Grep reads one named SQL fragment, `SEARCHABLE_TEXT_SQL` ("the text grep can search for this file"), computed once per row in a `LATERAL` subquery. Rows where it is `NULL` (small binary files, files in S3) are counted in `skipped_files` and never read.
- Order keeps the tree green after every task: the benchmark case first (to measure "before"), then the settings rename, then the column change with today's upload rule, then the new upload rule, then the grep summary rename, then the final checks and the "after" measurement.

**Tech Stack:** Rust 2024, axum, sqlx (Postgres 17), testcontainers via `mindmount-testkit` (Postgres `17-alpine`, RustFS), utoipa.

**Spec:** GitHub issue #37, "Small files in Postgres, whatever their content" (`gh issue view 37`), copied to `docs/specs/2026-11-12-small-files-in-postgres.md`. Read it with this plan. Repo rules: `AGENTS.md`. Terms: `docs/glossary.md`.

## Adaptations to the spec

The issue was written before the rename and the Postgres 17 bump. This plan applies:

- Today's names: crates `mindmount-*`, env vars `MINDMOUNT_*`, `mindmount.example.toml`, `docs/specs/2026-10-23-mindmount-server-design.md`.
- Postgres minimum is **17** (the issue says 16+). Docs say "Postgres 17+, built with lz4".
- `docs/product/` is git-ignored local notes: the initiative file is not edited or committed.
- Historical records keep the old names: `docs/plans/*` and the dated review/bug records (`docs/specs/2026-10-25-mindmount-clean-code-review.md`, `docs/specs/2026-11-07-mindmount-quality-review.md`, `docs/specs/2026-11-08-mindmount-open-bugs.md`) describe the code as it was. The "no code, config or doc refers to …" check covers code, config, README, glossary and the living design specs (server and mount design).
- `mindmount.example.toml` has no limits section today. Task 2 adds a short commented `[limits]` block with the two renamed keys and their defaults, so the example "uses the new names".
- `mindmount-cli/src/commands/search.rs` prints no skipped count; only its tests name the field. The CLI change for the grep rename is in those tests.
- The issue lists a `mindmount-client` `it` binary. There is none: the client's tests live in the server's `tests/it/client.rs`, which the server `it` run covers.
- The issue asks to mark `docs/product/initiatives/11-small-files-in-postgres.md` as specified. That file is git-ignored and exists only in the main checkout: Task 6 edits it there, locally, and never commits it.
- Tenant settings are JSONB read with `deny_unknown_fields`: a dev database whose tenant row still holds `inline_text_max_bytes` fails to load that tenant after the rename. Clean break, no backfill; the PR says so.

## Decisions for the controller (spec gaps, resolved here)

1. **`read-batch` returns content for text rows only.** The issue does not list it, but `ReadBatchItem.content` is a JSON string and the mount's prefetcher caches it as file content. A small binary file now answers like a blob file: `meta` and no `content`, so the client reads it with `GET`. `inline_lengths`, `inline_contents` and the prefix walk's `content_bytes` count and fetch only `content_is_text` rows.
2. **`write-batch` keeps refusing NUL.** `content_is_text = true` means "valid UTF-8 without NUL", and `convert_from` fails on NUL, so a batch item with NUL stays a `400` ("use PUT"). Batch rows bind their content as `bytea[]` and set `content_is_text = true`.
3. **`edit` keeps refusing NUL in `new`.** Edit is text in and text out.
4. **`SEARCHABLE_TEXT_SQL` and `GREP_PAGE_SQL` stay `const &str`.** A `macro_rules! searchable_text_sql` yields the fragment, and `GREP_PAGE_SQL` is built with `concat!`, so `query_plans` keeps importing a const and nothing new is a dependency.
5. **The `LATERAL` subquery ends in `OFFSET 0`.** Without it the planner pulls the subquery up and repeats `convert_from` in the filter and the select list, decompressing twice; `OFFSET 0` is the same fence the scope scan already uses (server spec, "Scanning").
6. **Unit tests vs. integration tests for the upload rule.** The issue lists the upload-rule cases as unit tests "no Docker". `ingest` needs a `BlobStore`, and the only one is S3. So the classification is a pure helper, `content_is_text(&[u8]) -> bool`, unit-tested in `ingest.rs` (NUL, UTF-8, invalid UTF-8, empty); the routing (Postgres vs. S3, one byte over the limit) is tested in `tests/it/ingest.rs` next to the existing ingest tests.
7. **The setting name `inline_max_bytes` is also a `read-batch` request field** (a per-request cap on returned content). They live in different structs (`TenantSettings` vs `ReadBatchRequest`) and the issue fixed the name; keep both, and say "tenant setting" or "read-batch field" in docs where both appear.
8. **Benchmark before/after.** The issue's decision 3 says the speed benchmark measures before and after. The bench has no binary case, so Task 1 adds "small binary write" and "small binary read" rows (printed, no target) and records the "before" numbers; Task 6 records "after". Both go in the PR.

## Global Constraints

- **One cargo command at a time.** The box has 2 vCPU. Never overlap `cargo test`, `cargo build` or `cargo clippy` (also across subagents). Run long commands with `run_in_background` and wait for the completion notice (or `kill -0 <pid>`); never `until ! pgrep -f …`.
- **Test ladder (AGENTS.md):** filtered tests while building (`cargo test -p mindmount-server --test it <module>::<name>`), the whole `it` binary of each changed crate once per task, `cargo test -p mindmount-server --test query_plans` in every task that changes SQL or a migration (Tasks 3, 4), `--test openapi` in Task 5, and `cargo test --workspace` + fmt + clippy once at the end.
- **TDD:** each behaviour starts with a test that fails on an assertion, not on a compile error.
- **Migrations:** a new file, `migrations/0005_small_files_in_postgres.sql`; never edit `0001`–`0004`. Postgres 17 is the minimum.
- **Clean break:** no aliases, fallbacks, serde renames or old-name env vars. No backfill of small binary files already in S3.
- **No new dependencies;** `Cargo.lock` does not change.
- **Known flake:** "test environment did not start" (testkit container start under load): rerun that test alone, note it, go on.
- **Docker hygiene:** never a global prune; tests clean up their own containers.
- **Words:** glossary terms or plain English; no item codes. Commit messages `type(scope): what changed`, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Stage by explicit path, never `git add -A`.
- **Mount:** no mount code changes. The CLI crate changes (settings command and tests), so Task 6 also runs the mount-feature clippy and `cargo test -p mindmount-cli --features mount` natively (Linux host). `docker/mount-e2e/run.sh` runs in CI; skipping it locally is stated in the PR.
- **Error for an edit of binary content:** `400 invalid_request`, message exactly `file is not UTF-8 text` (the message a binary S3 file gets today).
- **Settings error:** `400 invalid_request`, `inline_max_bytes must be at most {max_inline_setting}`.

## Review Focus

- **A text row whose bytes are not UTF-8** (broken invariant): grep and edit answer `500`, never panic (Task 3, `grep_answers_500_for_a_text_row_that_is_not_utf8`, `edit_answers_500_for_a_text_row_that_is_not_utf8`).
- **Range reads at the edges of small binary content** (`bytes=0-0`, a suffix range, a range past the end clamped): byte slices, never a UTF-8 boundary panic (Task 4, `small_binary_files_serve_ranges_and_head`).
- **An empty body** is text, stored in Postgres with `content_is_text = true`, and greppable as an empty file (Task 4, unit `empty_bytes_are_text` and `an_empty_file_is_stored_as_text`).
- **A file that changes kind across writes** (text → binary → text at one path, each under the limit): the flag follows each write, grep sees the file only while it is text (Task 4, `the_text_flag_follows_each_write`).
- **read-batch on a small binary file** returns `meta` without `content`, so the mount's prefetcher never caches non-text bytes as a string (Task 3, `read_batch_leaves_out_binary_content`).

---

### Task 1: Benchmark rows for small binary files ("before" numbers)

**Files:**
- Modify: `crates/mindmount-server/tests/bench.rs`

**Interfaces:**
- Produces: two printed rows, `small binary write (4 KiB)` and `small binary read (4 KiB)`, with p50/p99. No target in `targets`.

- [ ] **Step 1: Add the rows.** In `server_side_targets`, add `const SMALL_BINARY_BYTES: usize = 4 * 1024;` and a body that is not UTF-8 (`vec![0xff_u8; SMALL_BINARY_BYTES]`). A write request PUTs it to `/bin/b{i}.bin`; a read request GETs `/bin/b{i}.bin`. Warm both up with the others, time `POINT_SAMPLES` writes first (they create the files), then `POINT_SAMPLES` reads, and add both rows to `rows` (after "inline read"). Keep `targets` indexes correct (they index `rows` by position: move the new rows to the end of `rows`, or update the indexes).
- [ ] **Step 2: Check it compiles and lints.**
  Run: `cargo clippy -p mindmount-server --all-targets -- -D warnings`
  Expected: no warnings.
- [ ] **Step 3: Measure "before" (background, release build, several minutes).**
  Run: `cargo test --release -p mindmount-server --test bench -- --ignored --nocapture`
  Expected: the table prints both new rows. Save the whole printed table to the scratchpad as `bench-before.txt` and quote the two rows in the task report. A missed existing target is reported, not fixed here.
- [ ] **Step 4: Commit.**
  ```bash
  git add crates/mindmount-server/tests/bench.rs
  git commit -m "test(server): benchmark small binary writes and reads" -m "Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
  ```

### Task 2: Rename the inline settings (`inline_max_bytes`, `max_inline_setting`)

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (`TenantSettings`), `crates/mindmount-server/src/config.rs` (`TenantDefaults`, `positive_limits`, the config tests' key lists and asserts), `crates/mindmount-server/src/tenancy.rs` (`EffectiveSettings`), `crates/mindmount-server/src/store/settings.rs` (`validate`), `crates/mindmount-server/src/api/files.rs` (`ingest_limits`), `crates/mindmount-server/src/store/edit.rs`, `crates/mindmount-server/src/store/batch/write.rs`, `crates/mindmount-server/src/store/search/grep.rs` (the `GREP_PAGE` doc comment), `crates/mindmount-cli/src/commands/settings.rs` (variant `InlineTextMaxBytes` → `InlineMaxBytes`, key text, tests), `crates/mindmount-cli/src/commands/admin.rs` (tests)
- Modify tests: `crates/mindmount-server/tests/it/{settings,edit,history,isolation,client,jobs}.rs`
- Modify docs: `README.md` (settings section), `mindmount.example.toml`, `docs/specs/2026-10-23-mindmount-server-design.md` (the `settings` column comment, `PUT /v1/tenant/settings` row: "Inline limit")

**Interfaces:**
- Produces: `TenantSettings.inline_max_bytes: Option<usize>`, `TenantDefaults.inline_max_bytes: usize` (default `256 * KIB`), `TenantDefaults.max_inline_setting: usize` (default `MIB`), `EffectiveSettings.inline_max_bytes: usize`. Env vars `MINDMOUNT_LIMITS__INLINE_MAX_BYTES`, `MINDMOUNT_LIMITS__MAX_INLINE_SETTING`. CLI key `inline_max_bytes`.

- [ ] **Step 1: Write the failing tests.** In `tests/it/settings.rs`, a test `the_inline_limit_is_named_inline_max_bytes_and_capped_at_the_ceiling`:
  ```rust
  let app = TestApp::spawn().await;
  // the new name is accepted and stored
  // put_settings: a small local helper, `app.root().request(Method::PUT, "/v1/tenant/settings").json(&body).send()`
  let ok = put_settings(&app, json!({ "inline_max_bytes": 1024 })).await;
  assert_eq!(ok.status(), 200);
  // the old name is an unknown field (deny_unknown_fields): no alias
  let old = put_settings(&app, json!({ "inline_text_max_bytes": 1024 })).await;
  common::assert_refused(old, 400, ErrorCode::InvalidRequest).await;
  // above the 1 MiB ceiling
  let over = put_settings(&app, json!({ "inline_max_bytes": 1024 * 1024 + 1 })).await;
  let error = common::assert_refused(over, 400, ErrorCode::InvalidRequest).await;
  assert!(error.message.contains("inline_max_bytes must be at most 1048576"));
  ```
  Raw JSON keeps it red on assertions while the Rust field still has the old name. In `config.rs` tests, add `"inline_max_bytes"` and `"max_inline_setting"` to the env-key lists in place of the old ones (they fail: the env var sets nothing).
- [ ] **Step 2: Run them to see them fail.**
  Run: `cargo test -p mindmount-server --test it settings::` then `cargo test -p mindmount-server --lib config::`
  (Note: `tests/it/settings.rs` already has `put_settings(app, &TenantSettings)` and `settings_need_valid_values` already checks the ceiling and unknown fields. Name the raw-JSON helper `put_settings_json`, and keep only what is new: the new name is accepted, the old name is refused, and the exact message text.)
  Expected: FAIL on the status/field assertions.
- [ ] **Step 3: Rename** every field, variant, message, key and doc listed above (`grep -rn "inline_text_max_bytes\|max_inline_text_setting\|InlineTextMaxBytes" crates` must print nothing). Update the existing settings tests that used the old field. README: under the `settings set` paragraph, add a list of the three tenant settings and their meaning (`inline_max_bytes`: files whose body ends within this many bytes are stored in Postgres, default 256 KiB, at most the server's `max_inline_setting`, 1 MiB; a change applies to new writes only; `snapshot_retention_days`; `snapshot_keep_last`). `mindmount.example.toml`: a commented block
  ```toml
  # [limits]
  # inline_max_bytes = 262144     # tenant default: files up to this size are stored in Postgres
  # max_inline_setting = 1048576  # the highest inline_max_bytes a tenant may set
  ```
  (check the key placement against how `Config` flattens `limits`; the env test in `config.rs` shows `MINDMOUNT_LIMITS__<KEY>`).
- [ ] **Step 4: Run the tests.**
  Run: `cargo test -p mindmount-server --test it settings::`, `cargo test -p mindmount-server --lib`, `cargo test -p mindmount-cli --lib`
  Expected: PASS.
- [ ] **Step 5: Whole binaries once.** `cargo test -p mindmount-server --test it`, then `cargo test -p mindmount-cli --test it`. Expected: PASS.
- [ ] **Step 6: Commit.**
  ```bash
  git add crates/mindmount-proto/src/api.rs crates/mindmount-server/src/config.rs crates/mindmount-server/src/tenancy.rs \
    crates/mindmount-server/src/store/settings.rs crates/mindmount-server/src/api/files.rs crates/mindmount-server/src/store/edit.rs \
    crates/mindmount-server/src/store/batch/write.rs crates/mindmount-server/src/store/search/grep.rs \
    crates/mindmount-cli/src/commands/settings.rs crates/mindmount-cli/src/commands/admin.rs \
    crates/mindmount-server/tests/it/settings.rs crates/mindmount-server/tests/it/edit.rs crates/mindmount-server/tests/it/history.rs \
    crates/mindmount-server/tests/it/isolation.rs crates/mindmount-server/tests/it/client.rs crates/mindmount-server/tests/it/jobs.rs \
    README.md mindmount.example.toml docs/specs/2026-10-23-mindmount-server-design.md
  git commit -m "refactor(settings): rename the inline limit to inline_max_bytes and its ceiling to max_inline_setting" -m "Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
  ```

### Task 3: Store content as `BYTEA` with a text flag (upload rule unchanged)

The column changes type, so every content path changes in this one task. The upload rule stays today's (only text goes to Postgres), so behaviour is unchanged except where noted; Task 4 changes the rule.

**Files:**
- Create: `migrations/0005_small_files_in_postgres.sql`
- Modify: `crates/mindmount-server/src/ingest.rs` (`Stored`), `src/store/write.rs` (`StoredContent`, `store_content`, `NEW_FILE_COLUMNS`, `upsert_node`, `write_locked`), `src/store/audit.rs` (`SnapshotRecord`, `record_snapshot`, `record_snapshots`), `src/store/history.rs` (`SnapshotRow`, `SNAPSHOT_SQL`, restore), `src/store/files.rs` (`READ_CONTENT_SQL`, `read_inline_content`, `read_text`), `src/api/files.rs` (`Payload`, `StoredBody`, `load_payload`, `inline_body`, `load_for_append`, `current_content_stream`, `ingest_and_commit`), `src/store/batch/write.rs` (`apply_updates`, `apply_inserts`, `record_batch`, the NUL message), `src/store/batch/read.rs` (`inline_lengths`, `inline_contents`, prefix `content_bytes`, `Candidate`/`into_line` types), `src/store/search/grep.rs` (`SEARCHABLE_TEXT_SQL`, `GREP_PAGE_SQL`, `GrepRow`)
- Modify tests: `tests/common/mod.rs` (`db_insert_file`: add `content_is_text` = `true`), `tests/it/errors.rs` (line ~76 insert), `tests/it/schema.rs` (inserts at lines ~101 and ~140), `tests/it/batch.rs` (racer insert at line ~260), `tests/it/ingest.rs` (the `Stored::Inline` pattern), `tests/it/batch.rs` (`snapshotted` selects `convert_from(s.content, 'UTF8')` or `encode(s.content, 'escape')`, plus `s.content_is_text`; `stored_row` includes `content_is_text`), `tests/query_plans.rs` and `tests/bench.rs` (seed SQL: `convert_to(…, 'UTF8')` or `'x'::bytea`, and `content_is_text` = `true` where content is set), `tests/it/schema.rs`, `tests/it/search.rs`, `tests/it/edit.rs`
- Modify docs: `docs/specs/2026-10-23-mindmount-server-design.md` (the `nodes` and `snapshots` table snippets, line "PostgreSQL 17+, no extensions" → "PostgreSQL 17+ built with lz4 (the official images, RDS and Cloud SQL are), no extensions", and the grep bullets: the searchable-text fragment and the `LATERAL … OFFSET 0`)

**Interfaces:**
- Produces (Rust):
  - `pub enum Stored { Inline { bytes: Bytes, is_text: bool }, Blob(BlobKey) }` in `ingest.rs`.
  - `pub struct InlineContent { pub bytes: Vec<u8>, pub is_text: bool }` and `pub async fn read_inline_content(conn, tenant, node_id) -> AppResult<InlineContent>` in `store/files.rs`; `pub const READ_CONTENT_SQL: &str = "SELECT content, content_is_text FROM nodes WHERE tenant_id = $1 AND id = $2"`.
  - `SnapshotRecord { …, content: Option<&'a [u8]>, content_is_text: Option<bool>, … }`; `SnapshotRow { …, content: Option<Vec<u8>>, content_is_text: Option<bool>, … }`.
  - `NEW_FILE_COLUMNS` gains `content_is_text` right after `content`.
  - `pub const SEARCHABLE_TEXT_SQL: &str` and `pub const GREP_PAGE_SQL: &str` in `store/search/grep.rs`.
- Produces (SQL): `nodes.content BYTEA COMPRESSION lz4`, `nodes.content_is_text BOOLEAN`, the same on `snapshots`; constraints `nodes_content_has_text_flag`, `snapshots_content_has_text_flag`.

- [ ] **Step 1: Write the failing schema tests** in `tests/it/schema.rs`:
  - `content_and_its_text_flag_are_set_together`: as the owner, inserting a file row into `nodes` with `content = '\x61'::bytea` and `content_is_text = NULL` fails; a blob file row (`blob_sha256` set, `content` NULL) with `content_is_text = true` fails. The same two inserts into `snapshots` fail the same way. Fill every other required column (`content_sha256`, `size_bytes`, …) so no other check fires, and assert the violated constraint by name: `err.as_database_error().and_then(|e| e.constraint())` is `Some("nodes_content_has_text_flag")` / `Some("snapshots_content_has_text_flag")`, not just SQLSTATE `23514`. (Reuse `insert_root` for the carrier; for the blob row insert a `blobs` row first.)
  - `content_is_lz4_compressed_in_every_partition`:
    ```sql
    SELECT count(*) FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid
    WHERE c.relkind IN ('r', 'p') AND (c.relname LIKE 'nodes%' OR c.relname LIKE 'snapshots%')
      AND a.attname = 'content' AND a.attcompression <> 'l'
    ```
    returns `0`, and the same query with `= 'l'` returns more than `0`.
- [ ] **Step 2: Run them to see them fail.**
  Run: `cargo test -p mindmount-server --test it schema::`
  Expected: FAIL (column `content_is_text` does not exist / compression not `l`).
- [ ] **Step 3: Write the migration** `migrations/0005_small_files_in_postgres.sql` (header comment: why, and that it needs a Postgres built with lz4):
  ```sql
  ALTER TABLE nodes
      ALTER COLUMN content TYPE BYTEA USING convert_to(content, 'UTF8'),
      ALTER COLUMN content SET COMPRESSION lz4,
      ADD COLUMN content_is_text BOOLEAN;
  UPDATE nodes SET content_is_text = true WHERE content IS NOT NULL;
  ALTER TABLE nodes ADD CONSTRAINT nodes_content_has_text_flag
      CHECK ((content IS NULL) = (content_is_text IS NULL));
  -- the same four statements for snapshots (snapshots_content_has_text_flag)
  ```
  `nodes` and `snapshots` are hash-partitioned (32 partitions each, `0001_init.sql`). Do not rely on `SET COMPRESSION` recursing to existing partitions: after the parent statements, a `DO` block loops over `pg_inherits` for both parents and runs `ALTER TABLE <partition> ALTER COLUMN content SET COMPRESSION lz4` on each. The partition test in Step 1 checks the result.
- [ ] **Step 4: Change every content path** (the compiler and the existing tests guide; this list is the contract):
  - `ingest`: return `Stored::Inline { bytes: Bytes::from(head), is_text: true }` where it returns `Inline(text)` today (rule unchanged in this task).
  - `store_content` / `upsert_node` / `write_locked`: bind `inline_bytes: Option<&[u8]>` and `inline_is_text: Option<bool>` (both `None` for a blob); the insert takes one more parameter, so every `$n` after `content` in the single-row insert `VALUES` (`store/write.rs` ~355) shifts by one; the `UPDATE` (~334) also sets `content_is_text = $n`, so a text-to-blob write sets it to `NULL`. The snapshot record passes both.
  - `record_snapshot(s)`: one more column; `record_snapshots` unnests `$5::bytea[]` and a `bool[]` for the flag.
  - Batch write (text only): keep binding contents as `$N::text[]` and write `convert_to(u.content, 'UTF8')` in the SQL, so the Rust binds do not change; `apply_updates` sets `content_is_text = true`; `apply_inserts` selects `convert_to(u.content, 'UTF8'), true` for the two columns; snapshots get `Some(item.content.as_bytes())`, `Some(true)`. Keep the NUL refusal; its message stays "item content must not contain NUL characters; use PUT" and the code comment says why (text rows never hold NUL; binary goes through `PUT`).
  - Restore (`history.rs`): `(Some(bytes), Some(is_text))` → `Stored::Inline { bytes: Bytes::from(bytes), is_text }`; content without a flag → `AppError::internal("snapshot content has no text flag")`.
  - Reads (`api/files.rs`): `Payload::Inline(Bytes)`, `StoredBody::Inline(Bytes)`; `LiveInline` loads `read_inline_content(..).bytes`; `inline_body(bytes: Bytes, range)` slices bytes; `size` is the byte length. `?redirect=presigned` still serves Postgres content directly (no change in logic).
  - Append: `load_for_append` returns `Stored::Inline { bytes, is_text }` from `read_inline_content`; `current_content_stream` yields those bytes.
  - `read_text`: for a row in Postgres, `is_text == false` → `AppError::invalid_request("file is not UTF-8 text")`; `is_text == true` but not UTF-8 → `AppError::internal("a text row holds bytes that are not UTF-8")` (a `500`, never a panic). Blob branch unchanged.
  - Read-batch: `inline_lengths` and `inline_contents` add `AND content_is_text`; `inline_contents` selects `convert_from(content, 'UTF8')`; the prefix walk selects `CASE WHEN n.content_is_text THEN octet_length(n.content) END AS content_bytes`. Doc comments: "`None` for a file whose content is not text in Postgres".
  - Grep:
    ```rust
    /// The text grep can search for a file of `nodes n`: its content when the upload rule
    /// found it to be text, else `NULL` (binary content, or content in S3), which grep counts
    /// in the summary and never reads. `convert_from` cannot fail: only the upload rule sets
    /// the flag, after checking the bytes. Text extracted from documents later plugs in here.
    macro_rules! searchable_text_sql {
        () => { "CASE WHEN n.content_is_text THEN convert_from(n.content, 'UTF8') END" };
    }
    pub const SEARCHABLE_TEXT_SQL: &str = searchable_text_sql!();
    ```
    `GREP_PAGE_SQL` (built with `concat!`) selects `n.path, s.text` from `nodes n CROSS JOIN LATERAL (SELECT <fragment> AS text OFFSET 0) s`; every column gets the `n.` prefix; the pre-filter reads `s.text` where it read `content` (`s.text IS NULL OR $5::text[] IS NULL OR (CASE WHEN $6 THEN lower(translate(s.text, U&'\212A\017F', 'ks') COLLATE "C") ELSE s.text COLLATE "C" END) LIKE ANY($5::text[])`); `ORDER BY n.path LIMIT $7`. `GrepRow { path: String, text: Option<String> }`. Bind order unchanged. Update the doc comment above it.
- [ ] **Step 5: Write the broken-invariant tests** (they pass once Step 4 is right; they fail if a path panics or answers `200`):
  - `tests/it/search.rs` `grep_answers_500_for_a_text_row_that_is_not_utf8`: seed `/kb/a.md` = "needle"; `app.owner_sql("UPDATE nodes SET content = '\\xff'::bytea WHERE tenant_id = $1 AND path = '/kb/a.md'")`; `grep_response(app.root(), &grep_request("/kb", "needle"))` → status `500` (the route collects all lines before answering, so a failed page query is a plain `500`); a following `GET /v1/stat` still answers `200`.
  - `tests/it/edit.rs` `edit_answers_500_for_a_text_row_that_is_not_utf8`: same corruption on `/a.md`; the edit answers `500`.
  - `tests/it/batch.rs` `read_batch_leaves_out_binary_content`: write a text file `/t.md` and, as the owner, flip a second text file `/b.bin` to `content = '\xff00'::bytea, content_is_text = false`; read-batch by paths and by prefix both return `meta` for `/b.bin` with `content == None`, and `Some("…")` for `/t.md`.
- [ ] **Step 6: Run the focused tests.**
  Run (one at a time): `cargo test -p mindmount-server --test it schema::`, `… search::`, `… edit::`, `… batch::`, `… history::`, `… files_read::`, `… append::`, `… ingest::`
  Expected: PASS.
- [ ] **Step 7: Whole binary, query plans.**
  Run: `cargo test -p mindmount-server --test it`, then `cargo test -p mindmount-server --test query_plans`
  Expected: PASS; "grep page" and "read content" still use the `(tenant_id, path)` index. Also run `cargo clippy -p mindmount-server --all-targets -- -D warnings` (the bench must compile).
- [ ] **Step 8: Commit.**
  ```bash
  git add migrations/0005_small_files_in_postgres.sql crates/mindmount-server/src/ingest.rs \
    crates/mindmount-server/src/store/write.rs crates/mindmount-server/src/store/audit.rs crates/mindmount-server/src/store/history.rs \
    crates/mindmount-server/src/store/files.rs crates/mindmount-server/src/api/files.rs crates/mindmount-server/src/store/batch/write.rs \
    crates/mindmount-server/src/store/batch/read.rs crates/mindmount-server/src/store/search/grep.rs \
    crates/mindmount-server/tests/it/ingest.rs crates/mindmount-server/tests/it/batch.rs crates/mindmount-server/tests/it/schema.rs \
    crates/mindmount-server/tests/it/search.rs crates/mindmount-server/tests/it/edit.rs \
    crates/mindmount-server/tests/common/mod.rs crates/mindmount-server/tests/it/errors.rs \
    crates/mindmount-server/tests/query_plans.rs crates/mindmount-server/tests/bench.rs \
    docs/specs/2026-10-23-mindmount-server-design.md
  git commit -m "feat(server): store file content as lz4-compressed BYTEA with a text flag" -m "Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
  ```

### Task 4: Small files of any content go to Postgres

**Files:**
- Modify: `crates/mindmount-server/src/ingest.rs` (rule, `content_is_text`, doc comments, unit tests; drop the `NUL` "TEXT cannot store it" comment)
- Modify tests: `tests/it/ingest.rs`, `tests/it/files_read.rs`, `tests/it/files_write.rs` (`BLOB_BODY`), `tests/it/append.rs`, `tests/it/edit.rs`, `tests/it/search.rs`, `tests/it/history.rs`, and any other test the whole-binary run shows relied on "small binary goes to S3"
- Modify docs: `docs/specs/2026-10-23-mindmount-server-design.md` (Goals bullet, "Streaming uploads" step 1, "Edit" step 2, "Reads", the limits table row "Inline content", a Postgres operator note), `docs/specs/2026-10-24-mindmount-mount-design.md` (lines ~230 and ~586: "content in Postgres" instead of "inline text"; behaviour unchanged), `README.md` (production setup: Postgres built with lz4, and the operator suggestion `wal_compression = lz4`, a Postgres setting that compresses full-page images in the write-ahead log; the read-batch bullet: binary files carry no `content`), `docs/glossary.md` ("Inline content": any file, text or binary, whose body ends within the tenant's inline limit, 256 KB by default; only text inline content is searched by server grep and returned by read-batch)

**Interfaces:**
- Consumes: `Stored::Inline { bytes, is_text }`, `read_inline_content`, `SEARCHABLE_TEXT_SQL` (Task 3); `inline_max_bytes` (Task 2).
- Produces: `fn content_is_text(bytes: &[u8]) -> bool` (private, in `ingest.rs`).

- [ ] **Step 1: Write the pinning unit tests** in `ingest.rs` `#[cfg(test)] mod tests`: `nul_bytes_are_not_text` (`b"a\0b"` → false), `utf8_is_text` (`"héllo".as_bytes()` → true), `invalid_utf8_without_nul_is_not_text` (`[0xff, 0xfe]` → false), `empty_bytes_are_text` (`b""` → true). Add the function returning today's answer first (`!bytes.contains(&0) && std::str::from_utf8(bytes).is_ok()` already is the rule, so these pass at once; they pin it).
- [ ] **Step 2: Write the failing routing tests** in `tests/it/ingest.rs`, replacing `binary_and_large_text_become_blobs` and `utf8_with_nul_becomes_a_blob`:
  - `small_bytes_with_nul_are_stored_in_postgres_as_binary`: `b"a\0b"` with `limits(1024, …)` → `Stored::Inline { bytes, is_text: false }`, `bytes == b"a\0b"`, sha and size right.
  - `small_invalid_utf8_is_stored_in_postgres_as_binary`: `[0xff, 0xfe, 0x00, 0x01]` → `Inline { is_text: false }`.
  - `small_utf8_is_stored_in_postgres_as_text`: keep `small_text_is_inline_and_hashed` with `is_text: true`.
  - `an_empty_body_is_text`: `b""` → `Inline { is_text: true }`, size 0.
  - `a_body_one_byte_over_the_limit_goes_to_s3`: `vec![0xff; 1025]` with `limits(1024, …)` → `Stored::Blob(key)` whose object equals the input; keep the large-text-to-blob check.
- [ ] **Step 3: Run them to see them fail.**
  Run: `cargo test -p mindmount-server --test it ingest::`
  Expected: the binary cases FAIL (`Stored::Blob` where `Inline` is expected).
- [ ] **Step 3b: Write the request-path tests now** (the list in Step 6 below), before the rule changes, and run them (`files_read::`, `files_write::`, `append::`, `edit::`, `search::`, `history::`, one at a time) to see each fail on its storage assertion (a small binary body is still a blob). Then change the rule.
- [ ] **Step 4: Change the rule** in `ingest`: when `overflow.is_none()`, return `Stored::Inline { is_text: content_is_text(&head), bytes: Bytes::from(head) }` after the digest check, whatever the content. Update the doc comment of `ingest` ("Buffers at most `inline_max` bytes. A body that ends within that is stored in Postgres, whatever its content; …").
- [ ] **Step 5: Run the ingest tests.** `cargo test -p mindmount-server --test it ingest::` → PASS; `cargo test -p mindmount-server --lib ingest` → PASS.
- [ ] **Step 6: The request-path tests** (written in Step 3b, before the rule change; they pass now):
  - `files_read.rs` `small_binary_files_are_served_from_postgres`: PUT `[0x00, 0xff, 0x10, 0x80, 0x00]` to `/b.bin` → `201`; SQL as owner: `content IS NOT NULL AND content_is_text = false AND blob_sha256 IS NULL`, and no object under the tenant prefix (count `blobs` rows = 0); `GET` → `200`, same bytes, `content-length: 5`; `GET ?redirect=presigned` → `200` with the same bytes (no `302`).
  - `files_read.rs` `small_binary_files_serve_ranges_and_head`: on the same body, `Range: bytes=1-2` → `206`, `[0xff, 0x10]`, `content-range: bytes 1-2/5`; `bytes=0-0` → `[0x00]`; `bytes=-2` → `[0x80, 0x00]`; `bytes=3-99` → `[0x80, 0x00]`, `content-range: bytes 3-4/5`; `HEAD` → `200`, `content-length: 5`, no body.
  - `files_write.rs` `an_empty_file_is_stored_as_text`: PUT empty body → row has `content = ''::bytea`, `content_is_text = true`.
  - `files_write.rs` `the_text_flag_follows_each_write`: at `/k.dat` PUT "needle" (text), then `[0xff, b'n', b'e', b'e', b'd', b'l', b'e']` (binary), then "needle" again; after each, the row's `content_is_text` is `true`, `false`, `true`, and a grep for "needle" under `/` finds `/k.dat` on the first and third, and counts it skipped on the second.
  - `append.rs`: change `appending_…` with `/nul.md`: appending `[0u8]` to "text" keeps it in Postgres (`blob_sha256 IS NULL`, `content_is_text = false`, content `b"text\0"`); new `appending_to_a_small_binary_file_moves_it_to_s3_past_the_limit`: tenant `inline_max_bytes = 8`, PUT `[0xff; 4]`, append `[0xfe; 4]` → still in Postgres (8 bytes, binary); append `[0xfd]` → `blob_sha256 IS NOT NULL`, `content IS NULL`, `content_is_text IS NULL`; `GET` returns all 9 bytes in order.
  - `edit.rs` `binary_files_cannot_be_edited`: keep it for a binary file over the limit (in S3), and add `small_binary_files_cannot_be_edited`: the row is in Postgres (`content_is_text = false`) and the refusal's message is exactly `file is not UTF-8 text`. Both cases stay covered.
  - `search.rs` `grep_skips_small_binary_files_and_counts_them`: seed `/kb/t.md` = "pricing tiers" and `/kb/u.md` = "Pricing plans", PUT `/kb/b.bin` = `b"pricing\0tiers"` and `/kb/c.bin` = `[0xff] + b"pricing"`. Case-sensitive "pricing" → matches only `/kb/t.md`, summary `(true, None, 2)`; `case_insensitive: true` → `/kb/t.md` and `/kb/u.md`, skipped `2`; `GrepOutput::Files` and `Count` list the same two files. (Uses the summary helper with today's field name; Task 5 renames it.)
  - `history.rs` `a_version_of_a_small_binary_file_restores_its_bytes`: under an anchor with snapshots on, PUT `[0x00, 0x01, 0xff]` then PUT "text"; the first version's snapshot row has `content_is_text = false`; `GET ?at_change=` returns the three bytes; `restore` in place → `GET` returns them, and the entry's `content_sha256` equals the first write's.
  - `files_write.rs`: `BLOB_BODY` must still be an S3 object: make it larger than the default inline limit (`const BLOB_BODY: &[u8] = &[0xff; 256 * 1024 + 1];`, matching its `&[u8]` declaration at ~487), and update its doc comment (drop the "NUL … TEXT cannot hold" wording) ("over the default inline limit, so it always goes to object storage").
- [ ] **Step 7: Run the focused tests**, one at a time: `files_read::`, `files_write::`, `append::`, `edit::`, `search::`, `history::`. Expected: PASS.
- [ ] **Step 8: Whole binaries.** `cargo test -p mindmount-server --test it`, then `cargo test -p mindmount-server --test query_plans`, then `cargo test -p mindmount-cli --test it`. Fix every test that assumed a small binary body becomes a blob by giving it a body above the limit or a small tenant `inline_max_bytes`, never by weakening its assertion. Expected: PASS.
- [ ] **Step 9: Docs** as listed under Files. The server spec's "Streaming uploads" step 1 reads: "The server reads up to the tenant's inline limit (default 256 KB). If the stream ends there, the file is stored in Postgres (`BYTEA`, compressed by Postgres with lz4), whatever its content; `content_is_text` records whether it is valid UTF-8 without a NUL byte. Otherwise …". The Postgres requirement line from Task 3 gains the operator note: "Suggested: `wal_compression = lz4`."
- [ ] **Step 10: Commit.**
  ```bash
  git add crates/mindmount-server/src/ingest.rs crates/mindmount-server/tests/it/ingest.rs crates/mindmount-server/tests/it/files_read.rs \
    crates/mindmount-server/tests/it/files_write.rs crates/mindmount-server/tests/it/append.rs crates/mindmount-server/tests/it/edit.rs \
    crates/mindmount-server/tests/it/search.rs crates/mindmount-server/tests/it/history.rs \
    docs/specs/2026-10-23-mindmount-server-design.md docs/specs/2026-10-24-mindmount-mount-design.md README.md docs/glossary.md
  # plus any other test file Step 8 changed, by explicit path
  git commit -m "feat(server): store small files in Postgres whatever their content" -m "Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
  ```

### Task 5: Rename the grep summary's `skipped_blob_files` to `skipped_files`

**Files:**
- Modify: `crates/mindmount-proto/src/api.rs` (`GrepLine::Summary`, `GrepLine::summary`, the serialization test), `crates/mindmount-server/src/store/search/grep.rs` (`GrepRun` field and its uses), `crates/mindmount-cli/src/commands/search.rs` (tests), `crates/mindmount-server/tests/it/search.rs` (`summary` helper), `docs/specs/2026-10-23-mindmount-server-design.md` (`POST /v1/grep` row, grep bullets: "Files without searchable text (binary files and files in S3) are counted in `skipped_files` and never read")

**Interfaces:**
- Produces: `GrepLine::Summary { complete, truncated_reason, skipped_files: u64, files_scanned }`, `GrepLine::summary(truncated_reason, skipped_files, files_scanned)`.

- [ ] **Step 1: Write the failing test.** In the proto serialization test (`api.rs`, the one with `"skipped_blob_files": 2`), change the expected JSON key to `"skipped_files"`; in `tests/it/search.rs` add `grep_summary_names_skipped_files`: grep over a folder holding one small binary file, read the raw response body, and assert the last line's JSON object has key `skipped_files` = `1` and no key `skipped_blob_files`.
- [ ] **Step 2: Run them to see them fail.** `cargo test -p mindmount-proto --lib`, then `cargo test -p mindmount-server --test it search::grep_summary_names_skipped_files`. Expected: FAIL on the key.
- [ ] **Step 3: Rename** the field everywhere; `grep -rn "skipped_blob" crates docs/specs/2026-10-23-mindmount-server-design.md README.md` prints nothing.
- [ ] **Step 4: Run.** `cargo test -p mindmount-proto --lib`, `cargo test -p mindmount-cli --lib`, `cargo test -p mindmount-server --test it search::`, `cargo test -p mindmount-server --test openapi`. Expected: PASS.
- [ ] **Step 5: Whole binaries.** `cargo test -p mindmount-server --test it`, `cargo test -p mindmount-cli --test it`. Expected: PASS.
- [ ] **Step 6: Commit.**
  ```bash
  git add crates/mindmount-proto/src/api.rs crates/mindmount-server/src/store/search/grep.rs crates/mindmount-cli/src/commands/search.rs \
    crates/mindmount-server/tests/it/search.rs docs/specs/2026-10-23-mindmount-server-design.md
  git commit -m "refactor(grep): rename skipped_blob_files to skipped_files" -m "Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
  ```

### Task 6: Final checks and the "after" benchmark

**Files:** none expected; a fix found here goes in its own commit with its own test.

- [ ] **Step 1: Old names are gone.**
  Run: `grep -rn "inline_text_max_bytes\|max_inline_text_setting\|skipped_blob_files\|INLINE_TEXT" --exclude-dir=target --exclude-dir=.git . | grep -v "^./docs/plans/\|clean-code-review\|quality-review\|open-bugs"`
  Expected: no output.
- [ ] **Step 2: Format and lint** (one at a time):
  `cargo fmt --all --check`; `cargo clippy --all-targets -- -D warnings`; `cargo clippy --locked --workspace --all-targets --features mindmount-cli/mount -- -D warnings`.
  Expected: clean.
- [ ] **Step 3: Whole workspace** (background): `cargo test --workspace`. Expected: PASS; record the per-binary counts and times.
- [ ] **Step 4: Extra binaries:** `cargo test -p mindmount-server --test query_plans`, `cargo test -p mindmount-server --test openapi`, `cargo test --locked -p mindmount-cli --features mount`. Expected: PASS.
- [ ] **Step 5: "After" benchmark** (background): `cargo test --release -p mindmount-server --test bench -- --ignored --nocapture`. Save as `bench-after.txt` in the scratchpad; report the two small-binary rows next to Task 1's numbers, and the "inline read" and "literal grep" rows before/after (the `BYTEA` + `convert_from` change must not regress grep past its target).
- [ ] **Step 6: Mount e2e** is not run locally (CI runs `docker/mount-e2e/run.sh`); the PR says so.
- [ ] **Step 7: Initiative note (local only).** In the main checkout, mark `docs/product/initiatives/11-small-files-in-postgres.md` as specified with a link to issue #37. It is git-ignored: never stage or commit it.

## Self-review against the spec

- Schema (§1): Task 3 (migration, `CHECK`, lz4, schema tests). Upload rule (§2): Task 4. Settings (§3): Task 2. Request paths (§4): reads, ranges, `HEAD`, presigned (Task 3 code, Task 4 tests); append (Task 4); edit (Tasks 3, 4); batch write (Task 3); versions (Tasks 3, 4); audit unchanged; clients unchanged apart from the rename; no backfill. Grep (§5): Task 3 (`SEARCHABLE_TEXT_SQL`, `LATERAL`), Task 4 (skip and count), Task 5 (rename). Error handling: Tasks 2, 3, 4. Testing: unit and integration lists map to Tasks 2–5; `query_plans` in Tasks 3, 4, 6; `openapi` in Tasks 5, 6; CLI `it` in Tasks 2, 4, 5. Docs: server spec (Tasks 2–5), README (Tasks 2, 4), example TOML (Task 2), glossary (Task 4), operator note (Task 4). Done when: Task 6.
- Added beyond the spec: read-batch text-only content (decision 1), the benchmark rows (decision 8).
