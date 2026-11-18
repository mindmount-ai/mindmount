<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/mindmount-dark.svg">
    <img alt="mindmount" src="docs/assets/mindmount-light.svg" width="360">
  </picture>
</p>

A multi-tenant file service for AI agents. Files, folders, and links live in Postgres and
S3-compatible storage behind one HTTP API that enforces per-path permissions, keeps an audit
log of every change, and can keep the history of files in the folders you choose.

## Quickstart

```bash
docker compose up -d                       # postgres, RustFS (S3), migrations, mindmount (open mode)
curl -T Cargo.toml localhost:7070/v1/files/docs/cargo.toml
curl localhost:7070/v1/files/docs/cargo.toml
curl 'localhost:7070/v1/list?path=/docs'
```

Open mode (`MINDMOUNT_AUTH_MODE=none`) is for local use only: requests without identity
headers run as root in the `default` tenant. The compose stack connects as the table owner,
so the server logs that row-level security is bypassed; production does not (see
[Production setup](#production-setup)).

## Authentication

`auth.mode` (or `MINDMOUNT_AUTH_MODE`) selects one of two modes:

- **`jwt`** (the default). mindmount stores no users. It trusts JWTs from the issuers you
  configure:

  ```toml
  [[auth.issuers]]
  issuer = "https://app.example.com"
  audience = "mindmount"
  jwks_url = "https://app.example.com/.well-known/jwks.json"   # or public_key_file = "issuer.pub"
  ```

  Tokens carry `tenant`, `sub`, optional `groups`, `scope` (`fs:read fs:write fs:history fs:versions fs:admin`),
  and optional `paths` (prefixes the token is limited to). Allowed algorithms: EdDSA, ES256,
  RS256. ES256 keys must be on P-256: another curve fails at startup (a key file) or is skipped (a JWKS). The `Authorization` scheme is matched case-insensitively (`Bearer`, `bearer`), and a 401
  carries `WWW-Authenticate: Bearer`. A token naming an unknown key id triggers a JWKS refetch, at most once every 30 s
  per issuer.

  HS256 (a shared secret) is off by default. To accept it from one issuer, set
  `auth.allow_hs256 = true` and name the environment variable holding the secret, which
  must be at least 32 bytes; the secret itself never goes in the config file:

  ```toml
  [auth]
  allow_hs256 = true

  [[auth.issuers]]
  issuer = "https://app.example.com"
  audience = "mindmount"
  hs256_secret_env = "MINDMOUNT_ISSUER_SECRET"
  ```

- **`none`** (open mode, development only). The caller is taken from headers:
  `x-mindmount-tenant` (default `default`), `x-mindmount-principal`, `x-mindmount-groups`
  (comma-separated) and `x-mindmount-scope`. Without a principal the request runs as root.

### Development tokens

`mindmount.example.toml` trusts the development issuer `mindmount-dev` with the key in
`./dev-keys`, which is what `mindmount-server token mint` signs for by default (issuer
`mindmount-dev`, audience `mindmount`; override with `--issuer` and `--audience`). From
the repo root:

```bash
docker compose up -d postgres s3
mindmount-server migrate --database-url postgres://postgres:postgres@localhost:5433/mindmount
docker compose exec postgres psql -U postgres -d mindmount \
  -c "CREATE ROLE mindmount_server LOGIN PASSWORD 'change-me' IN ROLE mindmount_app"
mindmount-server keys generate --out ./dev-keys   # refuses to replace an existing pair without --force;
                                                  # issuer.key is readable by its owner only
AWS_ACCESS_KEY_ID=mindmountdev AWS_SECRET_ACCESS_KEY=mindmountdevsecret mindmount-server serve --config mindmount.example.toml &

export MINDMOUNT_TOKEN=$(mindmount-server token mint --key ./dev-keys/issuer.key \
  --tenant demo --sub alice --scope "fs:read fs:write fs:admin")
curl -H "Authorization: Bearer $MINDMOUNT_TOKEN" -T Cargo.toml localhost:7070/v1/files/docs/cargo.toml
mindmount ls /docs                      # the CLI reads MINDMOUNT_TOKEN
```

A new tenant's root grants `tenant:*` read and write, so every token of the tenant with
`fs:read` and `fs:write` can use it. To restrict a folder, set its ACL (`mindmount acl set`,
or `PUT /v1/acl`). Run `cargo run -p mindmount-server --` where `mindmount-server` is not installed, and
`cargo run -p mindmount-cli --` where `mindmount` is not installed.

## CLI

The `mindmount` binary talks to the server at `--server` / `MINDMOUNT_SERVER` (default
`http://localhost:7070`) and authenticates with `--token-file` / `MINDMOUNT_TOKEN_FILE` (a JWT
file) or `--token` / `MINDMOUNT_TOKEN`; the two conflict, and `--token` shows in process
listings. Against a
server in open mode (no token), `--tenant` / `MINDMOUNT_TENANT` names the tenant. It covers
the whole `/v1` API; paths are absolute mindmount paths. `mount` ignores the global
`--json`.

The CLI logs to stderr, so log lines never mix into a command's output. `RUST_LOG` replaces the
filter whole; without it the filter is `warn,mindmount_mount=info` (only warnings, plus the
mount's own progress lines), or `warn` for a mount started with `--quiet`.
`MINDMOUNT_LOG_FORMAT=json` switches to JSON lines.

**Files and folders**

| Command | Route | Meaning |
|---|---|---|
| `ls <path>` | `GET /v1/list` | List a folder (all pages). |
| `stat <path>` | `GET /v1/stat` | An entry's metadata, including its `metadata` JSON. |
| `tree <path> [-L <depth>] [--per-dir <n>] [-n <limit>]` | `GET /v1/tree` | Walk a folder breadth-first. |
| `cat <path>...` | `GET /v1/files/{path}` | Print files to stdout, in order. |
| `put <local\|-> <path>` | `PUT /v1/files/{path}` | Upload a local file or stdin. `put` of a local file sends its length, so the upload has a deadline (10 s plus 1 s per MiB); a file that grows while it is sent is uploaded up to its length at open, as with `curl -T`. A local file is hashed first and sent with its expected content hash, so a file changed during the upload is refused (`422`). `put -` (stdin), and a file that reports no length (a FIFO, a `/proc` file), must be answered within 60 s of the end of its input. |
| `edit <path> --old <text> --new <text> [--all] [--if-version <v>]` | `POST /v1/edit` | Replace text once, or everywhere with `--all`. |
| `mv [--overwrite] <from> <to>` | `POST /v1/move` | Move or rename. |
| `rm <path>` | `DELETE /v1/files/{path}` | Delete one file. |
| `rm -r <path>` | `POST /v1/delete-folder` | Delete a folder and everything under it. |
| `meta set <path> <json> [--if-version <v>]` | `PATCH /v1/metadata` | Set metadata; read it with `stat`. |
| `lookup (--id <uuid> \| --key <external key>)...` | `POST /v1/lookup` | Find entries by node id or external key. |
| `hash <local\|->...` | none | Print the content hash of local files, `<hash>  <file>` per file (the `sha256sum` layout), to compare with a stored file's `content_hash` without downloading it. Names are printed unescaped. |

**Search and history** (`history` needs `fs:history`; `show` and `diff` need `fs:versions`; `restore` needs `fs:versions` and `fs:write`; see "File history")

| Command | Route | Meaning |
|---|---|---|
| `grep [-i] [-F] [-l] [-c] [--include <glob>] <pattern> <path>` | `POST /v1/grep` | Search file contents. |
| `glob <pattern> <path>` | `POST /v1/glob` | Find paths by glob. |
| `history [-r] [-n <limit>] <path>` | `GET /v1/versions`, or `GET /v1/changes` | The versions of the file now at the path, following renames; for a folder (or with `-r`) the change log, with a notice when it is empty. |
| `show <path> --at <moment>` | `GET /v1/files/{path}?at=`, or `GET /v1/list?at=` | A file's content as it was (to stdout), or a folder's listing as it was. |
| `diff <path> --at <moment> [--to <moment>]` | two reads | A unified line diff of a text file between two moments (the second defaults to now); "binary files differ" for binary. Exit 0 same, 1 differ, 2 error. |
| `restore <path> --at <moment> [--to <path>] [--overwrite] [--if-match <etag> \| --if-unchanged-since <change>]` | `POST /v1/restore` | Write a file or a folder back as it was, as new versions; prints what was written, returned and deleted. `--overwrite` is for a file only. |

**Administration** (needs `fs:admin`, except `acl readable`, which needs `fs:read`)

| Command | Route | Meaning |
|---|---|---|
| `ln [--traverse] <target> <link>` | `POST /v1/links` | Create a link (target first, as Unix `ln`). |
| `ln -d <link>` | `DELETE /v1/links` | Delete a link. |
| `acl get <path>` | `GET /v1/acl` | The ACL carrier, whether it is explicit, and its entries. |
| `acl set <path> [<entry>...]` | `PUT /v1/acl` | Replace the path's entries; none means admin only. |
| `acl clear <path>` | `DELETE /v1/acl` | The path inherits its parent's ACL again. |
| `acl readable` | `GET /v1/acl/readable-ids` | The ACL carriers the caller can read. |
| `anchor set <path> --history on\|off\|inherit [--window-days <n>]` | `PUT /v1/anchors` | Make a folder an anchor, or set its history policy (`--history` is required). `inherit` takes the policy of the folder above, which also turns off an `on`. `--window-days` (1 to 365, 30 if not given) only with `on`. |
| `anchor ls <path>` | `GET /v1/anchors` | The anchors at or below a path with their policy, window, start, versions and bytes. |
| `anchor purge <path> [--before <moment>] [--yes]` | `POST /v1/history/purge` | Remove history below a path. Shows what would go and asks `y/N`; `--yes` skips the question; without a terminal and without `--yes` it refuses. |
| `anchor rm <path>` | `DELETE /v1/anchors` | Remove an anchor. |
| `settings get` | `GET /v1/tenant/settings` | Tenant settings. |
| `settings set <key>=<value>...` | `GET`, then `PUT /v1/tenant/settings` with `If-Match` | Change only the named keys; `key=default` clears one. |

`settings set` reads the current settings with their `ETag` and writes them back with only the
named keys changed, because the route replaces every setting. The write carries `If-Match`: when
another admin changed the settings in between, it reads them again and re-applies the named keys
(up to 3 times), so neither change is lost. Tenant settings need an `fs:admin` token without
`paths`, or with `/` among them.

The tenant settings:

- `inline_max_bytes`: files whose body ends within this many bytes are stored in Postgres.
  Default 256 KiB, at most the server's `max_inline_setting` (1 MiB). A change applies to new
  writes only.

An ACL entry is `<principal>=<access>`: the principal is `user:<id>`, `group:<id>` or
`tenant:*`, the access is `r` or `rw`. For example `user:bob=rw`, `group:eng=r`,
`tenant:*=rw`. Anything else is a usage error before any request.

Text output prints a control character in a name as its escape (`\n`, `\u{1b}`), so one
record stays one line; `--json` has the exact names.

`--json` prints the server's response shape (see `/v1/openapi.json`) as one JSON
document and a newline. `cat --json` prints `{path, etag, media_type, size_bytes,
content | content_base64}` per file (`content_base64` when the bytes are not UTF-8);
several paths print an array. Commands whose route returns nothing print
`{"deleted": path}`, `{"unlinked": path}`, `{"acl_cleared": path}` or
`{"anchor_removed": path}`. So `rm --json` prints `{"deleted": "<path>"}`, while
`rm -r --json` prints the server's `{"deleted": <count>}`. The server streams `grep` as
NDJSON; `grep --json` collects those records into one array (a CLI construct), each
`{"type": "match" | "file" | "summary", ...}`, the summary last.

Exit status: 0 on success, 1 on a request or I/O error, 2 on a usage error (clap's text,
also with `--json`). Errors go to stderr: `<code>: <message>` for a server error (for
example `not_found: /docs/a.txt`), `error: <message>` for a client error. With `--json`,
a request error is the server's error body, or `{"code": "client_error", "message": ...}`.
`cat` of several paths prints the ones it can read and exits 1 if any failed. A closed stdout
(`mindmount ls / | head -1`) is not an error: the command stops and exits 0, unless an earlier
path of the same `cat` already failed (then it exits 1). `cat` gives up on a file whose body
sends nothing for 10 s (the client's stall timeout) and reports a timeout.

## Concepts

- **Folders are implicit**: they exist while something is under them.
- **Anchors** are explicit folder rows that carry an ACL, a history policy or history stamps
  (when the folder's history started or ended), or are link targets.
- **ACL**: the nearest carrier (anchor or file) decides; entries name a `user`, `group`, or the
  whole `tenant`. A carrier with no entries is admin-only.
- **Links** (admin-only) point at a file or folder. Access is checked on the target. Search
  follows a link only when it was created with `traverse: true`.
- **File history**: in a folder whose history policy is on, every change of a file is kept as
  a version that can be read, compared and restored (see "File history").
- **Audit log**: every change is in the audit log (`/v1/changes`). A `/v1/changes` query
  runs under the search time budget (`limits.search_time_budget_ms`, 10 s): a recursive query
  over a huge tree that runs out answers 503 with `Retry-After`; narrow it with `since`,
  `until`, `actor`, `op` or a smaller `path`.

## File history

History is off until an admin turns it on for a folder. In a folder whose history is on, every
change of a file (save, create, delete, move, restore) is kept as a **version**, and the folder
can be read, listed, compared and restored as it was at any moment inside its history window.
Nothing else keeps history, and nothing else gets slower.

- **Policy and window.** `mindmount anchor set /work --history on --window-days 30` (`PUT
  /v1/anchors {path, history, window_days}`; `fs:admin`). `on`, `off` or `inherit`; a subfolder
  can override its parent. The window is 1 to 365 days (30 by default): a version is kept that
  long after the state it recorded ended, and the version that was current at the window's
  start is kept too. Turning history on writes a first version for every file already there
  (over `limits.max_subtree_nodes` entries below the folder the request is refused: turn it on
  per subfolder).
  Turning it off removes nothing: versions age out under their own window. `anchor ls /work`
  shows each anchor's policy, start, version count and bytes in Postgres and in S3.
- **What a version is.** Each version holds its own content: a copy of the inline bytes, or a
  copy of the live file's manifest (its chunks are shared and never copied in S3, and a chunk's
  object is deleted only once no file and no version holds its id). Saves by the same actor in
  the same clock minute merge into one version, and a save that changes nothing makes none; the audit log still records every
  save. A move, a delete and a restore are versions too.
- **Reading the past.** A moment is a change id or an RFC 3339 time. `mindmount history
  <path>` lists the versions of the file now at the path, following renames; for a folder (or
  with `-r`) it shows the change log, and an empty log prints a notice. `show <path> --at
  <moment>` prints a file as it was, or lists a folder as it was (one level: its direct files
  and folders); `diff <path> --at <moment> [--to <moment>]` compares two moments. The same
  over HTTP: `GET /v1/files/{path}?at=`, `/v1/stat?at=` and `/v1/list?at=`, `GET /v1/versions`.
  A path reused by another file reads the file that was there at that moment. A moment where
  the state had ended (a delete, a move out of versioned folders) answers `404`, never an older
  state. A folder view is refused where history did not cover the moment (before the history
  start, after it was turned off, or where it was never on), so a view is never partial.
  `stat?at=` of the folder whose anchor turns history on, when its parent is not versioned,
  answers `404` (no folder row is kept for it); `list?at=` of it, or `show`, works. `list?at=`
  of a folder that did not exist at that moment may answer an empty listing rather than `404`.
- **Restore.** `mindmount restore <path> --at <moment> [--to <path>]` writes the file as it was
  back, as a new version (history is never rewritten, so a restore can be undone). A file
  deleted since comes back as itself, with its history. A taken destination is `409` unless
  `--to` names another path or `--overwrite` is given. A folder restore is all or nothing: in
  folders whose history is on it writes back changed files, returns deleted ones and deletes
  files that did not exist then (recoverably); in a folder without history it only returns files
  where the path is free. A link, an anchor or a path the restore needs that something else
  holds refuses the whole restore. It writes at most `limits.history.max_restore_files` (1,000)
  files. Anchors are never restored, so a deleted folder that had its own ACL returns its files
  under the ACL of the folder above it; the caller must already read the deleted folder's ACL
  as it was when it ended, and write the folder above.
- **Purge.** `mindmount anchor purge <path> [--before <moment>]` removes history at or below a
  path, never a file's newest version. It is an admin action, and a purge of `/` holds the path
  lock and blocks writes in the tenant while it runs (bounded by `limits.max_subtree_nodes`
  versions), and its candidate scan reads every node id of the tenant before that cap applies. A purge that removes only folder records answers `versions: 0`.
- **Anchors that carry history.** An anchor that has a history start or end stays an inherit
  anchor when `DELETE /v1/anchors` or `DELETE /v1/acl` removes its policy or ACL, so a folder
  view before or after its history is still refused; deleting it again answers `204` and
  changes nothing else.
- **Who sees it.** A file's history follows the file's current access, as in Google Drive:
  whoever may read the file now sees all its versions, wherever they were written. For a deleted
  file, anyone who may read the ACL carrier recorded on its delete (its folder's, or its own when
  the file had its own ACL), while that carrier exists; once it is gone, only admins. Past folders follow the same rule. The change log (`/v1/changes`) is
  the audit log and keeps its own rule: a row is visible when the caller can read where it was
  recorded and where the node is now. The scopes: `fs:history` (the log and version lists:
  who, when, what, path, size, hash, no content), `fs:versions` (old content: `at` reads,
  diffs, point-in-time listings, restore; implies `fs:history`) and `fs:admin` (policy, purge;
  implies both). `fs:read` alone shows no history, so mint tokens with the scopes the work
  needs, for example `--scope "fs:read fs:write fs:history fs:versions"`. A token's `paths`
  apply to every path a history answer shows, for admins too.
- **Config.** `limits.history.max_restore_files` (1,000) caps a folder restore;
  `jobs.object_delete_interval_secs` (60) sets how often the delete worker runs (below).
  Expiry runs in `maintenance`.

## API

The OpenAPI document is served at `/v1/openapi.json` and describes every `/v1` operation:

- files: `GET`/`PUT`/`PATCH`/`DELETE /v1/files/{path}`, `/v1/stat`, `/v1/list`, `/v1/lookup`,
  `/v1/edit`, `/v1/batch`, `/v1/read-batch`;
- structure: `/v1/move`, `/v1/delete-folder`, `/v1/metadata`, `/v1/links`, `/v1/anchors`;
- permissions and settings: `/v1/acl`, `/v1/acl/readable-ids`, `/v1/tenant/settings`;
- search: `/v1/glob`, `/v1/grep`, `/v1/tree`;
- history: `/v1/changes`, `/v1/versions`, `/v1/restore`, `/v1/history/purge`, and `at` on
  `/v1/files/{path}`, `/v1/stat` and `/v1/list`; the policy is on `/v1/anchors`.

Conditional and retried requests:

- `If-Match` on `GET`/`HEAD` (also with `Range`) serves only that version; `412` otherwise.
- `GET` and `PUT /v1/tenant/settings` carry an `ETag`; `PUT` with `If-Match` stores the
  settings only while they still have that tag (`412` otherwise); without it, it replaces them.
- `If-None-Match` on `GET`/`HEAD`: one tag, a list, weak tags (`W/"…"`) or `*`; `304` when
  any names the current version. On `PUT` and `DELETE` only `If-None-Match: *`
  (create only) is accepted, and never together with `If-Match`: `400` otherwise. `PATCH`
  needs `If-Match` and refuses `If-None-Match`.
- `PUT`, `PATCH`, `DELETE` and `POST /v1/move` accept `Idempotency-Key: <uuid>`. A retry
  with the same key after a lost response gets the first attempt's result (kept 24 h,
  `jobs.idempotency_retention_secs`; after that the key is free for a new operation). Send
  the same flags on a retry: it gets the first answer as it was given, so a retry that adds
  `?manifest` gets an answer without a manifest. A key reused for another operation, or for a
  copy of another source, is `412`.
- `POST /v1/batch` takes a key per item (`key`, as `Idempotency-Key`), and the client retries
  a batch whose every item has one like a keyed `PUT`. `POST /v1/edit` takes no key. A `503`
  with `x-mindmount-not-started: true` (the buffered-body cap) means the request did nothing,
  so the client sends an edit, or a batch with an unkeyed item, again after its `Retry-After`
  (at most 5 s); any other failure of these is final. Other retries keep their backoff and do
  not read `Retry-After`.
- `POST /v1/batch` writes and deletes many files in one request (`multipart/form-data`): a
  first part `items`, JSON `{"items": [...]}` with `{"op": "put", "path", "body"}` or
  `{"op": "delete", "path"}` and the optional `if_match`, `if_none_match` (`"*"`), `key`,
  `media_type`, `metadata` and `external_key`, then one `application/octet-stream` part per
  put, named as its item's `body`. It answers `200` with one result per item, in order, each
  the status and entry or error its single-file route would give, plus the tenant's
  `inline_max_bytes`. At most 1,000 items, and put bodies of at most 64 MiB in all (the
  request may be 8 MiB larger for the item list and part headers): `413` beyond that. A
  malformed request (a missing part, the same path twice, a path above another item's) is
  refused whole with `400`.
- `PATCH /v1/files/{path}` with `If-Match` applies a librsync delta (the body) to that
  version: a delta write, answered as a `PUT` of the result would be. The server builds the
  new content from the old one, block by block: a 4 MiB block the delta leaves in place keeps
  its chunk, and only the blocks it touches are written, so an append or a small change sends,
  and writes, about the size of the blocks it touches. A malformed delta is `400`, a base no longer
  current `412`, a result over the file size limit `413`. There is no append route: an append
  is a delta of one copy and the new bytes.
- **Chunks and manifests.** A file over the inline limit is stored as 4 MiB chunks, each its
  own S3 object. `GET /v1/files/{path}?manifest` answers the file's manifest as JSON instead
  of its bytes: `{"chunk_bytes", "size", "chunks": [{"id", "hash"}]}`, chunk i covering bytes
  `i × chunk_bytes` up to the next chunk. It honours `If-Match` and `at`, and a file within the
  inline limit answers an empty `chunks` list. `PUT` and `PATCH` with `?manifest` answer the
  written file's entry plus its `manifest`. Every file streams through the server, with
  `Range`: there is no redirect to object storage.
- **Copy by reference.** `PUT /v1/files/{dest}` with `x-mindmount-copy-source: <path>`
  (percent-encoded, with its leading `/`), no body, and optionally
  `x-mindmount-copy-source-if-match: <etag>` copies a file without moving its bytes: the
  destination holds the same chunks. The token must read the source and write the destination;
  a source it cannot read is `404`, a changed source `412`, and a copy header with a body
  `400`. The destination's `If-Match`, `If-None-Match`, `Idempotency-Key` and `?manifest` work
  as on any `PUT`.
- **The content hash.** Every file's `content_hash` (in `stat`, `list`, write answers, the
  audit log and versions) is the Dropbox content hash: the SHA-256 of each 4 MiB block, then
  the SHA-256 of those digests in order, as lowercase hex. It is not the file's `sha256sum`;
  `mindmount hash <file>` computes it locally. `PUT` and `PATCH` accept
  `x-mindmount-content-hash: <hex>`, the hash the result must have: a mismatch is
  `422 content_mismatch` and nothing is stored. `Content-Digest: sha-256=…` keeps its meaning,
  the plain SHA-256 of the request body.
- `POST /v1/move` with `overwrite: true` and `target_if_match` replaces the destination only
  while it is still that version.
- `POST /v1/read-batch` prefix mode pages with `cursor` (the previous response's
  `next_cursor`), caps inline content with the read-batch field `inline_max_bytes` (`0`: metadata only),
  and with `include_links_and_anchors` also returns links and readable anchors. Only text files carry
  `content`; binary files, in Postgres or S3, return metadata only. A prefix read stops at
  the search time budget (`limits.search_time_budget_ms`) with `complete: false`, or answers
  `503` if it found nothing to return yet.
- A path is at most 4096 bytes and 128 segments deep (`400 invalid_path`; on a mount,
  `ENAMETOOLONG`). A delta holds at most 65,536 `COPY` commands (`422 delta_too_complex`); a
  mount sends the whole file instead. A feed message names at most twice `feed.max_folders`
  folders, and a feed cursor is at most 8 KiB; a longer one answers `start_over`.
- An entry whose path through a link would be over 4096 bytes is left out of `list` and
  read-batch, as in `tree`, `glob` and `grep`. So a `list` or read-batch page can be empty
  while `next_cursor` is set: keep following it until it is null.

Errors: every error an operation returns is a JSON `ApiError` (`code`, `message`,
`request_id`, ...), including a malformed body or query string (`400 invalid_request`) and
a body over a route's limit (`413 too_large`).
A request body with a field the API does not know is refused with 400 naming it, so that a
misspelled option (such as `if_version`) never runs unconditionally.

Outside `/v1`: `/health` (liveness) and `/ready` on the API port, and `/metrics` on its own
listener (`metrics_listen_addr`). `/ready` answers `200 {"status":"ready"}`, and
`503 {"status":"shutting_down"}` once the instance is shutting down; it checks no dependency.

## Configuration

`mindmount-server serve --config mindmount.toml` (or `MINDMOUNT_CONFIG`). Every key can be overridden
with `MINDMOUNT_*` env vars, `__` separating nested keys:

| Variable | Key | Notes |
|---|---|---|
| `MINDMOUNT_DATABASE_URL` | `database_url` | The server's (non-owner) login role. |
| `MINDMOUNT_AUTH_MODE` | `auth.mode` | `jwt` (default) or `none`. |
| `MINDMOUNT_LISTEN_ADDR` | `listen_addr` | Default `0.0.0.0:7070`. |
| `MINDMOUNT_METRICS_LISTEN_ADDR` | `metrics_listen_addr` | Prometheus `/metrics`. Default `0.0.0.0:9464`; keep it off the public network. |
| `MINDMOUNT_BLOBS__BUCKET` | `blobs.bucket` | Also `BACKEND`, `REGION`, `ENDPOINT`, `FORCE_PATH_STYLE`, `PREFIX`. |
| `MINDMOUNT_LIMITS__*` | `limits.*` | Size, batch and search limits, for example `max_subtree_nodes` (100000), the most nodes a folder delete or move may touch before it answers `413`. All are per instance, `db_max_connections` (32) included. `[limits.history]` `max_restore_files` (1,000) caps a folder restore. |
| `MINDMOUNT_JOBS__*` | `jobs.*` | `ENABLED`, `MAINTENANCE_INTERVAL_SECS` (300), `OBJECT_DELETE_INTERVAL_SECS` (60), `IDEMPOTENCY_RETENTION_SECS` (86400). |
| `MINDMOUNT_FEED__*` | `feed.*` | The change feed, per instance: `MAX_CONNECTIONS` (10000; 0 refuses every feed), `MAX_FOLDERS` (2000 per feed), `CHECK_INTERVAL_MS` (250), `IDLE_SECS` (20), `CONNECTION_AGE_MIN_SECS` (600), `CONNECTION_AGE_MAX_SECS` (900), `CHECK_ROW_LIMIT` (50000: a check that would read more rows starts every feed over from a fresh snapshot) and `CHECK_STATEMENT_TIMEOUT_MS` (1000: how long one statement of a check may run). |
| `MINDMOUNT_SHUTDOWN_DRAIN_SECS` | `shutdown_drain_secs` | Default 5, may be 0. After SIGTERM the instance keeps serving this long with `/ready` at 503, then stops. |
| `MINDMOUNT_MIGRATE_DATABASE_URL` | — | Owner role for `mindmount-server migrate`. |
| `MINDMOUNT_LOG_FORMAT` | — | `json` for JSON logs. |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | — | Exports traces over OTLP when set. |

See `mindmount.example.toml` for a full file.

The server image runs as the non-root uid/gid 10001, so bind-mounted config and key files must be
readable by it.

## Production setup

Postgres 17+ built with lz4 (the official images, RDS and Cloud SQL are): file content kept in
Postgres is compressed with lz4. Suggested: `wal_compression = lz4`, a Postgres setting that
compresses full-page images in the write-ahead log.

1. **Database roles.** Run migrations as an owner role:
   `mindmount-server migrate --database-url postgres://owner@…`. The migration creates the
   `mindmount_app` group role. The server connects as a separate login role that is a member
   of it and does *not* own the tables. Row-level security is enabled but not forced, so a
   table owner (or a `BYPASSRLS` role, or a superuser) bypasses it, and tenant isolation then
   rests on the application alone. The server logs a warning at startup when its role
   bypasses row-level security.

   ```sql
   CREATE ROLE mindmount_server LOGIN PASSWORD '…' IN ROLE mindmount_app;
   ```

2. **Lock table.** Writes take one transaction-scoped advisory lock per path: the written
   path exclusively and every ancestor folder shared, all in one statement in a global path
   order. A single-file write, move, link or ACL change needs only a few dozen. A
   `POST /v1/batch` needs one per distinct path across its items, roughly
   `items × (ancestor folders not shared with other items + 1)`, plus a few hundred relation
   locks. Measured on stock Postgres with 1,000-item batches holding their locks: the
   first row by `two_npm_like_batches_fit_stock_postgres` (`tests/it/batch.rs`), two
   batches at once; the second once, by a one-off run of the same measurement that is not
   kept as a test:

   | Batch | Advisory locks per batch |
   |---|---|
   | 1,000 files of an `npm ci` (100 packages in one `node_modules`) | 1,203 |
   | 1,000 files, each 5 folders deep in its own chain (worst case) | 5,002 |

   Postgres sizes its shared lock table as `max_locks_per_transaction × (backend slots +
   max_prepared_transactions)`, where the backend slots are `max_connections` plus the
   autovacuum workers, background workers and WAL senders: about 7,800 entries with the
   Postgres 17 defaults (64 × 122). Two `npm ci` batches at once (2,406) fill less than half of
   it, even counted against `max_connections` alone (6,400). Size it for your peak of
   concurrent worst-case batches, about 5,000 entries for each writer that sends one:
   `max_locks_per_transaction ≥ 5,000 × writers / max_connections`, for example 256 with
   100 connections for four at once. Two worst-case batches at once (10,004) held on the
   stock test container only because a full lock table borrows from Postgres's unallocated
   shared memory, which other uses share and nothing reserves; once that runs out, a batch
   fails with "out of shared memory".

3. **Object storage.** S3-compatible bucket; credentials come from the standard AWS chain
   (env vars, IAM role / IRSA). Every object is written with one plain `PUT`, so the bucket
   needs no lifecycle rule. `mindmount-server chunks check [--tenant <database id>]
   [--queue-orphans]` lists a tenant's chunk objects and reports the ones no file, version,
   pending upload or queued delete holds (orphans) and the chunks a file or version holds whose
   object is gone (missing). It prints one JSON line per finding and a summary, logs to stderr,
   and exits 0 when nothing is found, 1 when anything is reported and 2 when the check failed.
   `--queue-orphans` only queues the orphans for the delete worker, which checks each id again
   before it deletes an object.

4. **Background jobs** run inside `serve`: `maintenance` (history expiry and idempotency-key
   prune, every `jobs.maintenance_interval_secs`, 5 min) and `object_deletes` (deletes the S3
   objects of chunks no file or version holds any more, after a grace of one hour, checking each
   chunk id first, and retries failures with backoff; every `jobs.object_delete_interval_secs`, 60 s). Each instance checks every 30 s whether a job is
   due; the last finish of each job is a row in the `job_runs` table, so the schedule is shared
   and survives restarts. A job runs on one instance at a time: the instance that runs it holds
   that job's Job lock, a Postgres transaction-scoped advisory lock, for the whole run.
   `jobs.enabled = false` keeps one instance from running jobs; the others still do.

   The Job lock's transaction can end before the run does (the connection breaks, or a
   timeout ends it: Postgres `idle_in_transaction_session_timeout` or `transaction_timeout`,
   PgBouncer `idle_transaction_timeout`, a network device that drops idle connections). The run
   goes on and still records its finish, but another instance may start the same job, so two
   runs overlap until the first ends. Every job is safe to run twice at once. Set those
   timeouts longer than the longest job run, or accept the overlap.

5. **Several instances.** Run two or more `mindmount-server serve` behind a load balancer on one
   Postgres database and one bucket; no instance keeps state another needs, and a tenant
   settings change is seen by every instance at once.
   - Use the same config and the same JWT issuers on every instance.
   - Run `mindmount-server migrate` once, connected directly to Postgres, before starting new code.
     `serve` never migrates.
   - Limits are per instance. **Connections:** N × `limits.db_max_connections`, plus room for
     `migrate` and admin sessions, must stay at or below Postgres `max_connections`;
     otherwise put PgBouncer in front. With jobs enabled, `limits.db_max_connections` must be
     at least 3 (checked at start): each of the two jobs holds one connection for its Job
     lock, and they can run at the same time, plus one for a run's queries. **Lock table:**
     the `max_locks_per_transaction` rule in item 2 counts the batches running at once across
     all instances, so its peak grows with N; PgBouncer does not change it.
   - PgBouncer: `serve` works through PgBouncer 1.21+ in transaction mode with
     `max_prepared_statements` set (sqlx uses named prepared statements). `migrate` takes a
     session advisory lock, so it connects to Postgres directly.
   - Point the load balancer's health check at `/ready`, not `/health`. On SIGTERM `/ready`
     turns 503, every response carries `Connection: close`, the job loops stop, and after
     `shutdown_drain_secs` the instance stops accepting connections and finishes in-flight
     requests. The drain plus the longest in-flight request must fit in the orchestrator's
     grace period (Kubernetes `terminationGracePeriodSeconds`, 30 s by default). A running job
     gets 20 s from SIGTERM, then is aborted and stays due for another instance.
   - Scrape `/metrics` on every instance; the counters and histograms add up.

6. **Slow clients.** A request body that sends nothing for `limits.body_idle_timeout_secs`
   (60) fails with 400; a long upload that keeps sending is never cut. A large upload waits
   at most `limits.upload_slot_wait_secs` (30) for one of `limits.large_upload_concurrency`
   slots, then gets 503 with `Retry-After`. `batch` and `edit` read their whole body
   before they run; at most `limits.buffered_body_concurrency` (8) of them run at once per
   server, and the next waits up to `limits.buffered_body_wait_secs` (10) for its turn, then
   gets 503 with `Retry-After` and `x-mindmount-not-started: true`. The client sends such a
   request again after at least its `Retry-After` (up to 5 s), and waits up to 60 s for an
   `edit` or `batch` answer.

7. **Reverse proxy.** A proxy in front of the server must let a request body of at least
   72 MiB through: a `POST /v1/batch` carries up to 64 MiB of put bodies (`BATCH_MAX_BYTES`)
   plus up to 8 MiB for its item list and part headers (`BATCH_OVERHEAD_BYTES`). nginx allows
   1 MiB by default; set at least `client_max_body_size 72m;` (a `PUT` of a large file needs
   up to `limits.max_file_bytes`). A smaller limit refuses large batches with `413`.

8. **Observability.** Prometheus metrics at `/metrics` on `metrics_listen_addr` (default
   `0.0.0.0:9464`), not on the API port. The endpoint is unauthenticated: expose that port only
   to your scraper. Set `OTEL_EXPORTER_OTLP_ENDPOINT` to export traces.

## Performance

`cargo test --release -p mindmount-server --test bench -- --ignored --nocapture --test-threads=1`
(one benchmark at a time, so none times the other's load; add `feed_check_cost` for the change
feed's check-cost gates alone) seeds one
tenant with 110,000 files (22,000 folders) and 20 neighbour tenants in the same partition,
then times requests over loopback HTTP. The targets are steady-state: before sampling, the
benchmark opens every pooled database connection and sends each kind of request across all
of them, and every request is built before its timer starts. Results on a 2-vCPU arm64 Linux
box with Postgres in Docker (database round trip ≈ 0.23 ms), release build, one run:

| Operation | Target | p50 | p99 | Met |
|---|---|---|---|---|
| stat | p99 < 10 ms | 0.79 ms | 0.99 ms | yes |
| inline read | p99 < 10 ms | 0.99 ms | 5.5 ms | yes |
| list, first page of 22k children | p50 < 5 ms | 5.04 ms | 14.0 ms | no, by 0.04 ms |
| literal grep over 110k files | p50 < 500 ms | 278 ms | 293 ms | yes |
| `batch`, 1,000 files | p50 < 300 ms | 125.09 ms | 138.87 ms | yes |
| `batch`, 1,000 files, deep paths | — | 133.25 ms | 148.31 ms | — |

The list code is unchanged since an earlier run on an Apple-silicon Mac with Postgres in
Docker Desktop (round trip ≈ 0.28 ms, the slower of two runs), which met every target: stat
p50 1.0 ms, inline read 1.0 ms, list 3.1 ms (p99 6.0 ms), grep 170 ms. The first request on a
fresh connection pool is slower and is not held to the targets: stat about 32 ms, inline read
about 5.5 ms, list about 171 ms on the Linux box (about 6 ms, 4–5 ms and 39 ms on the Mac).
A batch takes all its advisory locks in
one statement, so its time no longer grows with one database round trip per lock (before:
1,000-file batch p50 359 ms, deep 927 ms, with a 0.33 ms round trip). The list query is
planned for its actual parameters on every call: a cached generic plan made the list p50
flip between runs from about 3 ms to about 12.5 ms.

## Mount

`mindmount mount` shows a tenant's files (or one subtree of them) as a folder, so programs
that only know how to read and write files can work on mindmount. It is Linux only (FUSE)
and part of every Linux build of `mindmount` (the `Dockerfile`'s `mount` target holds that
binary). It needs `/dev/fuse` and `fusermount3` (the `fuse3` package: `fuser` always mounts through
`fusermount3`, even as root). Never run it on a macOS or Windows host; use a Linux
container.

```
mindmount mount <mountpoint> [--server URL] [--root /path] [--read-only]
               [--token-file F | --token JWT] [--tenant T]
               [--uid N --gid N] [--cache-dir D] [--config F] [-q|--quiet]
```

- `<mountpoint>`: where to mount; created if missing. A stale mount left there by a dead
  process is lazily unmounted on start.
- `--server` (`MINDMOUNT_SERVER`, default `http://localhost:7070`): the mindmount server.
- `--root` (default `/`): the server path shown at the mount point. Several subtrees mean
  several mounts.
- `--read-only`: every write returns `EROFS` locally, with no request.
- A `create` or `mkdir` in a folder the server shows as not writable returns `EACCES` at once, for
  root too, with no request.
- `--token-file` (`MINDMOUNT_TOKEN_FILE`): a JWT file, re-read when it changes and after a
  `401` (the request is then retried once). It conflicts with `--token`, as for every command.
- `--token` (`MINDMOUNT_TOKEN`): a fixed JWT. With neither, the mount uses open mode (no
  token) in `--tenant` (`MINDMOUNT_TENANT`, default `default`), which works only when the
  server runs with `auth.mode = "none"`.
- `--uid` / `--gid`: the owner shown for every entry; give both or neither. Set them to
  the workload's user. They default to the mount process's own user and group. The mount
  is opened to other users (`allow_other`); the kernel checks the shown modes and the
  server checks the token.
- `--cache-dir` (default `/var/cache/mindmount`): a parent folder for the mount's content
  cache and write buffers. Several mounts may share it: each works only inside its own
  locked `mount-<random>/` folder and removes only the marked folders that crashed mounts
  left behind, never anything else.
- `--config`: a TOML file with tuning settings (see [Mount settings](#mount-settings)).
- `-q` / `--quiet` (`MINDMOUNT_QUIET`, which takes true/false, 1/0, yes/no or on/off): hide the
  mount's start, stop and save-report lines. The `quiet` setting in `--config` does the same;
  `RUST_LOG` wins over all three.

The mount runs in the foreground.

How it behaves:

- Change feed: the mount keeps one websocket to the server (`GET /v1/feed`) and subscribes
  the folders it uses (a lookup, `stat`, open, read or write uses the folder that holds the
  path; a listing uses the folder itself), at most 2,000, each until 20 s after its last use.
  The server takes only folders the token can see; a missing or unreadable folder stays on
  the 1 s rule and is tried again at a use a second or more later (a folder made through the
  mount reaches the server when something in it is saved).
  The server sends a line for each change in them and a cursor about every 250 ms. The
  cursor says how old its snapshot is when it is written, after any wait on the server; the
  mount adds the longest time it may have spent on the network (its largest recent ping
  round trip, or a ping still unanswered), so a trusted answer is at most about 1 s old. While
  the cursor keeps arriving, a subscribed folder answers lookups, `stat`s, "not found" and `ls`
  from the mount's cache with no request, and a change made by another mount or an API
  client still shows within about 1 s: its line updates or drops what the mount holds and the
  kernel's cached name. An access change (a grant, a revoke, an anchor added or removed) or a
  link change ends every subscription below it (the server confirms only folders a token can
  see, so it names only paths the token knows), so newly readable files show within about
  1 s too. A token learns when such a change happens above a folder it can see, never what
  it hides; an access edit high up makes the mounts below list again on their next use. A link's
  entry, and folders at or below a link, stay on the 1 s rule. Without a feed (the server
  refuses it, or the connection is lost) every answer falls back to the 1 s rule within 1 s;
  the mount reconnects (a random 0–1 s, then 1 s doubling to 30 s) and catches up. The mount
  pings the server every 5 s; a connection silent for 10 s (a cut with no close) is given up.
  After a silent end, a 1011 close (the server keeps failing on this token's lines) or a 1008
  close (the token expired) the backoff keeps doubling, plus a random 0–1 s, instead of
  starting over. A "not found" the feed keeps is cached by the kernel only while the feed's
  trust lasts. When the
  server sends `start_over` (it lost its place, for example after repeated failed checks),
  the mount drops its trust and subscribes again after a random 0–1 s; folders are listed
  again only when used. No setting turns the feed off.
- Names and attributes are cached for 1 s (longer in a subscribed folder, see above), folder
  listings are fetched on every `opendir` (except in a subscribed folder the feed keeps up to
  date), and file content is cached on disk, validated by the file's ETag. Files
  larger than 8 MiB are read with ranged requests instead of being fetched whole, and
  cached by chunk: 1 MiB ranges of the file's 4 MiB chunks, keyed by chunk id. Opening
  such a file fetches nothing; its first read fetches the file's manifest (which chunk
  holds which bytes) once per version. A range of a chunk another mount's save did not
  change is never downloaded again, so re-reading a large file after a small change
  elsewhere fetches only the changed chunk. This mount's own save of a large file leaves
  the ranges it holds in the cache. A sequential reader keeps four ranges fetched ahead
  (`read_ahead_ranges`). A file that grows past 8 MiB just before it is opened is still
  read by ranges, never downloaded whole. If another writer saves a new version of a
  large file while it is open, reads fail rather than mix versions: `EIO` for ordinary
  (page-cached) reads, since the kernel reports any failed page read as `EIO`, and `ESTALE` for `O_DIRECT`
  reads. The conflict is listed in `/.mindmount/errors`; opening the file again reads the
  new version.
- Opening a file for writing downloads nothing (one metadata lookup), however large it is.
  The file's write buffer holds only what was written or read: a read of a part not held (a
  hole) fetches it first as 1 MiB ranges of the version the buffer started from (from the
  content cache when it has them; the first hole read fetches the file's manifest), never
  over written bytes. If another writer replaced that
  version, the read fails with `ESTALE` and the buffer is lost, as a lost save is. Handles
  that read it through this mount's write buffer (opened while it is being written) share
  it, so one's save never makes another's reads fail; a read-only handle opened before the
  file was opened for writing stays on its own version and reads `ESTALE` after this mount's
  save. Before this mount deletes or renames over a file being written here that a handle
  reads, it fetches the file's holes, so that handle keeps reading it.
- A change to a file over the inline limit is sent as a delta write (`PATCH`): an append or
  writes at offsets (`>>`, `dd conv=notrunc`, a database) send about the bytes written, with
  nothing downloaded; a rewrite of the whole file (`O_TRUNC`, as an editor or an agent
  saves) sends a librsync delta against the version this mount read or saved, when every
  range of it is still in the content cache. A new file, a file within the inline limit, a delta of half
  the file or more, and a rewrite of a file not read here send the whole file. Full uploads
  and rewrites carry the expected content hash; a delta the server refuses with
  `422 content_mismatch` is listed in `/.mindmount/errors` as a mount bug and sent again whole. A delta of more than
  65,536 `COPY` commands is never sent: the file goes whole (`422 delta_too_complex` from the
  server is answered the same way).
- Folder prefetch: when a program probes names that are not there (a package manager looking for
  files), the second miss in a folder within 1 s lists the folder once (one page of up to 1,000
  names) instead of asking the server about each name. For 1 s the listing answers lookups in
  that folder, found or not found; the mount's own changes always win, and a failed listing is
  never taken as "not found". A name another mount or an API client creates (or deletes) can take up to 1 s to show to a lookup
  in a folder this mount just listed; an `ls` of the folder shows it at once, unless a recursive
  walk is in progress.
- A listing that answers `404` (nothing visible at or below the folder) answers every name in it "not found" for 1 s.
- The first miss in a folder this mount made lists it at once, and `mkdir` takes a name a recent listing lacks as free, with no `stat`.
- A `404` from `stat` is kept for 1 s like a found record, so the checks right after a lookup send no second `stat`; a lookup it answers is cached by the kernel only for the time it has left.
- During `rm -r`, a folder's attributes come from its record (less than 1 s old) through this mount's deletes below it: about one `stat` per folder per second.
- A recursive read does not start while this mount has a delete queued or in flight at or below its root.
  Every `opendir` counts toward the walk, also one a kept listing answers, so a walk is
  recognised before its first delete even when its upper folders answer from kept listings.
  A walk over an unchanged kept tree sends no request: a kept listing starts the read only
  after this mount added something below the walk's root.
- Saves are grouped. Written data is queued on `close`, and `close()` of a queued new file returns
  before the save, while `close()` of an edited file waits for its save and fails with `ESTALE` if another mount saved first; a file saved directly (see below: over the inline limit, a
  replay) still waits and returns its own error. A file only created or truncated is queued at its last release (see
  below). A closed file waiting in the queue keeps its content in memory, so the files the
  queue holds use no open files in the mount process; that memory is at most about three full
  batches, about 192 MiB (direct saves of files over the inline limit are not counted; each
  holds its own upload body). The mount sends the queue as one batch request (`POST /v1/batch`) once
  `group_commit_window_ms` (10 ms) has passed since the first entry, or when 1,000 entries or
  64 MiB are waiting, with one batch in flight at a time. `unlink` of a file is queued the
  same way, from the mount's record of the file whatever its age (no `stat` first), and hides
  the name at once, so `rm -r` of a large tree sends a few batches, not a
  request per file, and its `rmdir` answers locally. If the file changed on another mount since the
  record, the server refuses the delete: a line goes to `/.mindmount/errors` and the file shows
  again. `fsync` (on any descriptor, so `sync F`
  works) sends the queue, waits, and saves directly what the queue does not take; a rename, a truncate of a closed file and an `rmdir` that cannot answer
  locally first send the queue and wait for the answer. A file the batch cannot carry (over the
  tenant's inline limit, 256 KiB by default) is saved directly.
  Saves are conditional on the version this mount
  last read or saved for the file (else the version current when it was opened for
  writing). If someone else changed the file since, the save fails with `ESTALE` and the
  problem is listed in `/.mindmount/errors` (operation `save`, `delete`, or `create` for a
  lost exclusive create). For a new file's queued save, an error reaches `close` only for a descriptor
  opened before the failure, and once; otherwise the next `fsync` of the file reports it. There are no conflict
  copies.
- `cp a b` (coreutils 9.0+; also Node `fs.copyFile` and Python 3.14 `shutil`) copies a whole
  file by reference with `copy_file_range`: one request, no bytes sent or downloaded, for any
  file up to about 4 GiB. The source's unsaved edits are saved first, and `cp` over an
  existing file replaces the version it truncated. Any other copy call (an offset, part of a
  file), or a copy the server refuses (the source changed or is gone), is copied by the
  kernel through read and write. A copy whose answer is lost may have landed: `cp` then
  fails with `EIO` (a `save` line in `/.mindmount/errors`) and the mount saves nothing over
  the destination; check it and copy again.
- Within one mount, a reader sees writes that are not saved yet.
- A file replaced by a folder (or the reverse) on another client shows as the new kind;
  descriptors already open on the old file keep reading it and save nothing. A folder made
  or a file created in this mount and not saved yet keeps its kind instead, and so does a
  folder with such a file below it: its save then fails with an error rather than losing
  the data. The unsaved file stays readable by name: copy it elsewhere (`cp`) and close it
  to save its contents. Once the file is closed, the folder shows the server's file.
- The `mtime` and `ctime` of a change that waits for its save are the local change time.
  This mount keeps that time for the version it saved, until a rename, which shows the
  server's time of the move. Other mounts, and this mount after a restart, show the
  server's time, so `mtime` can differ across mounts and moves once on remount.
- A folder's `mtime` and `ctime` are the time of this mount's last create, delete, rename,
  `mkdir` or `rmdir` in it (or of its own `mkdir`) when that is later than the server's; the
  server gives a folder that exists only through its files no time. A queued save landing
  does not change it.
- `echo two > f` saves once, and `cat a > b` of a file on the mount is one copy request with no bytes uploaded. A file changed only by `O_TRUNC`, a plain
  create or a `truncate` (`touch`, `: > f`) is saved when its last descriptor is
  released, just after `close()` returns. Other mounts and API clients do not see the file
  until its batch is answered (not while another descriptor keeps it open). `>>` onto a file
  over the inline limit sends one delta of the new bytes; onto a smaller file it reads the
  file (from the cache, or one ranged read) and saves it whole in a batch.
- Exclusive create (`O_EXCL`): a name on `immediate_claim_names` (default `["*.lock"]`) claims
  the name on the server at once with an empty file, and `EEXIST` if it exists, so lock files
  stay exclusive across machines. Any other name is created locally and sent once with
  "must not exist"; a name another machine created in the meantime makes that save fail with
  `ESTALE` (an errors line, operation `create`).
- A folder made with `mkdir` answers "not found" for names it does not know for
  `negative_ttl_ms`, with no request; listing it ends that. Files another machine writes
  inside show within about 1 s.
- After a lost answer (timeout, dropped connection, `5xx`) the queued saves and deletes keep
  their idempotency keys and are sent again in the background (100 ms, doubling, up to 5 s),
  so a save is never applied twice. A direct save keeps its key, its kind and its
  `?manifest` flag for the next `flush` or `fsync` (as it does when a `2xx` answer cannot be
  read): a lost `PATCH` is retried as a `PATCH`, and when the answer may be the
  earlier attempt's, one more save follows with a new key (so a lost answer costs about three
  times the change on the network). While one at or below a path is being retried, `rename`,
  `unlink` and `rmdir` of that path fail with `EIO` or `ETIMEDOUT` and change nothing. A batch
  that fails as a whole fails every `fsync` waiting on it, including that of a file still
  queued behind it. A batch the server refuses as a whole (`400`, or `413`) fails its files
  with `EIO`; they are not sent again by the mount, `fsync` returns `EIO` until the file is
  written again, and the errors line for a `413` says "the request body is over a limit on the
  path to the server (a proxy body-size limit?)". A `401` or `403` still refused after the
  mount reloads its token fails the batch's files the same way, with the error a single save
  would get: they are sent again only once written again. After the last close, unsaved
  written data that was never queued is discarded and listed in `/.mindmount/errors`.
- A save or create inside a folder being renamed waits for the rename and lands under the
  new name.
- Empty folders exist only in the mount until a file is written inside them.
- Links appear as symlinks. They cannot be created through the mount. A link whose target
  is outside the mount root (`--root`) reads as `[../…/].mindmount/outside-root/<target>`,
  which never resolves, so it can never reach a file on the host.
- There are no executable bits: run scripts with their interpreter.
- Some names are rejected when creating a path below the mount root and return `EPERM`:
  `__pycache__`, `.tox`, `.mypy_cache`, `.pytest_cache`, `.cache`, `*.swp`, `*.swo`,
  `*~`, `.#*` and `4913`. `node_modules`, `.venv`, `venv`, `target` and `.git` are allowed. Replace
  the list with `rejected_names`.
- A reverse proxy in front of the server must let a request body of at least 72 MiB through
  (nginx: `client_max_body_size 72m;`, its default is 1 MiB), or large batches fail with `413`
  (see Production setup).

### The status folder

`/.mindmount/` at the mount root is virtual and read-only. It is not shown in listings or
`grep -r`, and a server entry with that name at the mount root is hidden.

- `status`: `key: value` lines: server, root, read-only, `reachable`, last success, last
  error, token expiry, dirty buffers, `queued: <entries>` (saves and deletes waiting for the
  next batch), `batch in flight: <items or 0>`, cache usage and request counts. `reachable` is
  `unknown` before the first request, then `yes` or `no`. Reading the file fails if the
  mount process is gone, so it works as a health check (an empty folder does not). The
  change feed adds five lines:
  - `feed: connected`, `reconnecting` or `refused` (the server answered the last attempt
    `503`: draining, full, or serving no feeds);
  - `feed folders: N`, the folders subscribed;
  - `feed cursor age: N ms`, since the last cursor's snapshot as trust counts it, the
    longest network time included (`none` before the first);
  - `answers trusted by feed: N`, answers used past the 1 s freshness because the feed kept
    them;
  - `repeat requests in subscribed folders: N`, `stat`s and listings for a path whose answer
    the mount held, in a confirmed folder.
- `errors`: the last 100 problems, one line each (time, operation, path, error, detail),
  such as saves lost to `ESTALE`. The same lines go to the mount's log (standard
  output). A line repeating the previous one's operation, path and error within 1 s is
  dropped.
- `df` and other free-space checks see a synthetic 1 TiB, all free.

### Shutdown

On `SIGTERM` or `SIGINT` the mount first lazily detaches itself (new opens stop; files
that are open still save when they are closed), then sends the queue, batch after batch, and
uploads every other dirty buffer at once within `shutdown_flush_deadline_secs`, and logs any
it could not save (entries still queued, and files whose batch was refused, included), then waits up to
5 s for the FUSE session to end. If processes still hold the mount, it saves (or logs as
not saved) the writes they made since, within at most 2 s, and exits regardless. A second
`SIGTERM` or `SIGINT` during this stops the mount at once: it logs how many buffers were not
saved and exits with status 1. A batch still in flight when the deadline passes is reported
as not saved, yet the server may still apply it after the report. The whole shutdown takes at
most `shutdown_flush_deadline_secs` plus 5 s. If someone unmounts it instead, every file was
already closed: written data its own close did not save was discarded and listed in
`/.mindmount/errors`, so there is nothing left to save and the mount exits.

## Mount settings

The `--config` TOML file may set any of these keys; leave out the ones you do not need.
Unknown keys are an error.

| Key | Default | Meaning |
|---|---|---|
| `attr_ttl_ms` | `1000` | How long the kernel caches attributes and names (must be above 0) |
| `negative_ttl_ms` | `1000` | How long the kernel caches "not found" after a real `404`, and how long a new folder answers "not found" itself |
| `metadata_freshness_ms` | `1000` | How long a file's metadata record is trusted without the change feed, and how long after the feed's last cursor it stays trusted with it (must be above 0) |
| `cache_capacity_bytes` | `1073741824` | Size limit of the on-disk content cache |
| `whole_file_max_bytes` | `8388608` | Files up to this size are fetched whole; larger ones by ranges |
| `read_ahead_ranges` | `4` | 1 MiB ranges fetched ahead of a sequential reader of a large file (0: none) |
| `max_in_flight` | `64` | Requests to the server at the same time |
| `shutdown_flush_deadline_secs` | `20` | Time allowed to upload dirty buffers at shutdown |
| `group_commit_window_ms` | `10` | How long saves wait in the queue before they are sent as one batch; `0` sends as soon as no batch is in flight |
| `immediate_claim_names` | `["*.lock"]` | Name patterns (globs) whose exclusive create claims the name on the server at once |
| `rejected_names` | the list above | Name patterns (globs) refused with `EPERM` |
| `quiet` | `false` | Hide the mount's start, stop and save-report lines |

A TTL of 0 is refused: it turned `ls -l` on 20,000 entries into 100,000 requests.

## Running the mount as a sidecar

[`docker/mount/docker-compose.example.yaml`](docker/mount/docker-compose.example.yaml) runs the server, a
mount container and an unprivileged workload that sees the mounted files:

```bash
docker compose -f docker/mount/docker-compose.example.yaml up -d --build
docker compose -f docker/mount/docker-compose.example.yaml exec workload ls -l /workspace/fs
docker compose -f docker/mount/docker-compose.example.yaml down -v
```

- The mount container gets `/dev/fuse`, `SYS_ADMIN` and, on hosts with AppArmor,
  `apparmor:unconfined`. The workload gets nothing.
- A FUSE mount made in one container reaches another container only through a bind mount
  whose source is on a shared mount: `rshared` on the sidecar and `rslave` on the
  workload. On Docker Desktop the source must be inside the Linux VM under
  `/var/lib/docker/...` (other VM paths are not shared); on Linux any path works.
  `MINDMOUNT_SHARE_DIR` sets the parent folder and defaults to
  `/var/lib/docker/mindmount-share`.
- Set `--uid` and `--gid` to the workload's user (the example uses `1000:1000`). The image
  enables `user_allow_other` so the workload can reach the mount.
- Health checks read `/.mindmount/status`. If the sidecar is gone, the mounted folder is
  empty, so check the status file rather than the folder.
- Give the container a `stop_grace_period` longer than the flush deadline plus 5 s
  (the example uses 30 s with the default 20 s deadline) so a stop saves dirty buffers.
- A sidecar that died without unmounting leaves a dead mount in the share folder, which
  blocks `docker compose down -v`. `docker/mount/cleanup-share.sh <share-dir>` lazily
  unmounts it and removes the folder.

## Kubernetes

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

- The sandbox has no token and no privileges.
- Whoever writes the token file is the platform's job. A common pattern: the platform
  projects a Kubernetes ServiceAccount token into the sidecar only, its backend verifies it
  (TokenReview), looks the sandbox up by pod uid, and returns a short-lived JWT that the
  sidecar writes to the token file. The mount re-reads the file when it changes.
- After a sidecar restart the mount lazily unmounts the stale mount and mounts again.
- gVisor and Kata runtimes may not propagate mounts; verify per runtime.
- A node-level driver could hand the sidecar an open `/dev/fuse` descriptor (`fuser`'s
  `Session::from_fd`) so that `privileged` is not needed. That is feasible and not built.

## Mount limitations

- The mount keeps an inode and a small per-file entry for every path it has seen until it
  exits (FUSE `forget` is not honoured), so a long-running mount over a large tree grows
  slowly.
- Renaming a folder with more than `limits.max_subtree_nodes` (100000) nodes fails with `EFBIG`.
- Ctrl-C does not interrupt a hung request: `fuser` 0.18 does not handle `FUSE_INTERRUPT`,
  so the request ends at its timeout. `SIGKILL` works at once.
- Shared writable `mmap` works when the program writes through the mapping and then
  closes the file or calls `msync` (`fsx` with mmap operations passes). A write through
  a mapping after the file's last descriptor was closed, with no `msync`, is not
  uploaded: it is discarded when the mapping goes away and listed in `/.mindmount/errors`.
- Hard links, symlink creation, special files, owners and modes are not supported.
- A mount does not tell its processes apart for conflicts: one mount, one actor.
- A create inside an empty folder that a rename is replacing is not held back (only the
  rename's source is).
- Server folders are implicit. A folder the mount empties itself (`rm`, `mv` of its last
  entry) stays as an empty folder in that mount only, like one made by `mkdir`: other
  mounts do not see it and a restart forgets it. A folder emptied by another client or
  mount vanishes, so a process working inside it gets `ENOENT`, unless this mount
  removed something from it earlier and has not seen it on the server since (then it is
  kept as well).
- An empty folder this mount keeps or made with `mkdir` shows only this mount's entries
  until a listing of its parent shows it, or a lookup finds an entry below it (that folder
  and every local folder above it); from then on it is listed from the server.
- Right after `ftruncate`, `stat` can still show the attributes from before it; the new
  times show once the 1 s attribute cache expires.
- A read of a part of an open file not held locally fails with `ESTALE` once another writer
  replaced the version it started from, also for a read-write handle that changed nothing
  (SQLite reading a database another agent writes): reopen the file. Several SQLite writers
  on one database across mounts are not supported.
- A write-only open after another writer's change shows the old version through the buffer
  (its content and size) until its save fails with `ESTALE`.
- A rewrite is sent whole when the file was not read through this mount, when one of its
  ranges was evicted from the cache before the `O_TRUNC`, or when it is rewritten in place
  without truncation.
- Files of 8 MiB or less are cached by version: after a small change by another mount, the
  next read downloads such a file whole again (at most 8 MiB).
- A file over about 4 GiB is copied through read and write (a full upload), not by
  reference: one `copy_file_range` reply cannot carry its size. git, rsync and Python 3.13
  and older always write their copies.
- A save of a large file writes only the 4 MiB chunks it touches. A database committing in one
  place costs about one chunk, but writes scattered over a file rewrite every block they touch
  (256 random 4 KiB writes into 1 GiB touch about 162 of its 256 blocks, about 650 MiB of
  object storage, none of it sent by the mount), and an insert near the top of a file rewrites
  every later block.

## Mount benchmark

`docker/mount-e2e/run.sh --bench` runs the smoothness benchmark (`tests/bench.py`) on
mount B (direct to the server, no proxy) before the e2e suite and prints the table below.
Requests are the mount's own counters from `/.mindmount/status`, read through a descriptor
held on `/.mindmount` so that reading them never walks (and revalidates) the mount root.

Two assert modes:

- **Requests** (default, `BENCH_ASSERT=1`): a missed request count or request kind fails
  the run. These are deterministic, so CI runs this mode. `BENCH_ASSERT=0` only reports.
- **Time** (`BENCH_ASSERT_TIME=1`): a missed time target fails the run too. Times depend
  on the machine; without this flag a time miss is reported as `slow` and does not fail.

`run.sh` compiles release binaries into the images. `MINDMOUNT_E2E_BINARIES=<folder>` uses the
`mindmount` and `mindmount-server` binaries in that folder instead (a Linux build of both
binaries, for the Docker host's CPU). CI passes the debug binaries its check job built, so CI's benchmark times are not
comparable with the table below; only its request counts are asserted.

Measured 2026-10-25 (after the final-review fixes) on an Apple M4 Pro, Docker Desktop
29.7.2 (14 CPUs, 13.6 GiB for the VM), release builds from `docker/mount/Dockerfile` (now the `Dockerfile`'s `mount` target) and
the server `Dockerfile`. Two full runs on fresh stacks: `run.sh --bench` (exit 0, e2e all
green) and `BENCH_ASSERT_TIME=1 run.sh --bench` (exit 1 on the `find` and cold 50 MB
read times). The same machine was slower that day than in earlier runs: the tree before
the fixes, benchmarked the same day, measured `find` 0.57 s, first `grep -r` 1.59 s and
the cold read 0.75 s.

| Operation | Spec target | Run 1 | Run 2 (time asserted) | Met |
|---|---|---|---|---|
| `ls -l`, 20,000 entries | ≤ 1 s, ≤ 20 list, ≤ 3 stat per started second, nothing else | 0.85 s, 23 (list 20, stat 3) | 0.81 s, 23 | yes |
| `find`, 5,120 files in 585 folders | ≤ 0.5 s | 0.56 s, 9 (read_batch 6, list 2, stat 1) | 0.53 s, 9 | requests yes, time no (0.57 s before the fixes) |
| First `grep -r` | ≤ 2 s | 1.58 s, 22 (read_batch 12, list 3, stat 7) | 1.56 s, 26 | yes |
| Repeat `grep -r` | ≤ 1.5 s, metadata-only subtree pages, no content re-transfer | 1.16 s, 20 (read_batch 12, get 0) | 1.14 s, 26 | yes |
| Editor-style save | ≤ 5 requests | 3 (put 1, move 1, stat 1) | 3 | yes |
| 50 MB read, cold | ≥ 150 MB/s (≤ 0.33 s) | 0.43 s (117 MB/s), 50 ranges + 3 stat | 0.40 s (124 MB/s), 50 ranges | requests yes, time no |
| 50 MB read, repeat | no content `GET`/range, ≤ 1 `stat` | 0 requests, 0.008 s | 0 | yes |
| `stat` of a cached entry | 0 requests | 0 | 0 | yes |
| `>>` append to a 15 MB file | 1 request | 1 (append) | 1 | yes |

What the request counts rest on:

- A range is fetched once: concurrent reads of the same range (the kernel's 128 KiB
  pieces in flight, a read-ahead) join one request, and each range gets at most one
  read-ahead. Before this, a cold 50 MB read sent 166–182 ranges for 50 chunks.
- A repeat recursive walk leaves content out of its subtree pages while the content cache
  has evicted nothing since the walk that brought the content; unchanged files open from
  the cache. In the benchmark, `find` brings the content and both `grep -r` runs reuse it.
- A `grep -r` that runs longer than the 1 s freshness window reads its subtree a second
  time (12 `read_batch` pages instead of 6) and re-stats the entries whose records
  expired; that is the walk's length, not a failed read.
- `ls -l` on 20,000 entries is 20 `list` pages. Its `stat`s revalidate the path walk
  (mount root, benchmark folder, listed folder) each time the 1 s TTL expires, so a slower
  run sends more of them; the benchmark allows 3 per started second (`3 * (floor(s) + 1)`)
  and no other kind of request.

The cold 50 MB read still misses its time target. Each change was measured on its own
(cold read, seconds): before the fixes 0.75; reading only the requested bytes of a
cached chunk 0.60 (measured while other tests ran); four chunks of read-ahead instead of
one 0.36; asking the kernel for 4 MiB of read-ahead and 64 background requests 0.40;
caching downloaded chunks off the read path, with O(log n) eviction, 0.41. Diagnosis:
the range requests are no longer what the reader waits for (the time stopped moving once
four chunks were read ahead), and the server alone serves 50 sequential 1 MiB ranges at
160–330 MB/s from the runner container. What is left is the kernel's read path. FUSE
cannot raise read-ahead above what the kernel offers at `init` (its block-device
read-ahead, 128 KiB by default), so `cat` arrives as about 400 reads of 128 KiB, one or
two at a time, and each read is a round trip through the kernel, the FUSE loop thread and
a tokio task: about 1 ms each in this VM, about 0.4 s in all. (The per-read cost is an
estimate from those numbers, not a profile.) Going faster needs the kernel side: a larger
`read_ahead_kb` for the mount's backing device (a host setting) or larger FUSE reads
(`max_pages`). Neither is done in v1.

## Development

```bash
cargo test                                                     # needs Docker (testcontainers)
cargo test --release -p mindmount-server --test bench -- --ignored --nocapture --test-threads=1   # benchmark
```

Without `--release` the benchmark measures a debug server, which is slower and misses the
targets.
