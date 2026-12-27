# HTTP API

Back to the [docs index](README.md).

The OpenAPI document is served at `/v1/openapi.json` and describes every `/v1` operation:

- files: `GET`/`PUT`/`PATCH`/`DELETE /v1/files/{path}`, `/v1/stat`, `/v1/list`, `/v1/lookup`,
  `/v1/edit`, `/v1/batch`, `/v1/read-batch`;
- structure: `/v1/move`, `/v1/delete-folder`, `/v1/metadata`, `/v1/executable`, `/v1/links`, `/v1/anchors`;
- permissions and settings: `/v1/acl`, `/v1/acl/readable-ids`, `/v1/tenant/settings`;
- search: `/v1/glob`, `/v1/grep`, `/v1/tree`;
- history: `/v1/changes` (filters `since`, `until`, `principal`, `actor`, `op`, `path` with
  `recursive`; each entry has a `principal` and an `actor`), `/v1/versions` (each version has
  both too), `/v1/restore`, `/v1/history/purge`, and `at` on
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
  `media_type`, `metadata`, `external_key` and `executable`, then one `application/octet-stream` part per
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
  `422 content_mismatch` and nothing is stored.
- `POST /v1/move` with `overwrite: true` and `target_if_match` replaces the destination only
  while it is still that version.
- A move of a file over a file is a save of the destination: it keeps its id, versions, links,
  metadata, external key and ACL, and takes the moved file's content and media type. The moved file
  is deleted, and its own external key, metadata, ACL and links go with it. The change log shows a
  `write` and a `delete` with one `operation_id`, and no `move`. Until the destination's next write,
  the moved file's last `ETag` is accepted for it as well as its own.
- `DELETE /v1/files/{path}` and `POST /v1/delete-folder` also remove every link to what they delete,
  even a link in a folder the caller cannot see. The change log shows an `unlink` for each.
- **External keys** (`x-mindmount-external-key` on a `PUT`, `external_key` in a batch put) are unique
  in the tenant. A key that a file at another path has is refused with `409 external_key_conflict`,
  even when the caller cannot see that file, so do not put secrets in keys. For example, use
  `doc-4821`, not a customer's name.
- **Executable files:** a file's entry has `executable`, `false` for a new file. Set it with
  `PATCH /v1/executable` (`{"path": "/run.sh", "executable": true}`), or while writing: the header
  `x-mindmount-executable: true` on a `PUT`, or `executable` in a batch put or in a move over a file.
  Otherwise every save keeps it. It is no part of the file's version, so the ETag stays.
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
