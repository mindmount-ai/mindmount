# Concepts

mindmount is a multi-tenant file service for AI agents. Files, folders and links live in Postgres and S3-compatible storage behind one HTTP API that enforces per-path permissions, keeps an audit log of every change, and can keep the history of files in the folders you choose. Back to the [docs index](README.md).

- **Folders are implicit**: they exist while something is under them.
- **Anchors** are explicit folder rows that carry an ACL, a history policy or history stamps
  (when the folder's history started or ended), or are link targets.
- **ACL**: the nearest carrier (anchor or file) decides; entries name a `user`, `group`, or the
  whole `tenant`. A carrier with no entries is admin-only.
- **Links** (admin-only) point at a file or folder. Access is checked on the target. Search
  follows a link only when it was created with `traverse: true`. Deleting a file or folder also
  removes every link to it, wherever the link is, even in a folder the caller cannot see.
- **File history**: in a folder whose history policy is on, every change of a file is kept as
  a version that can be read, compared and restored (see [File history](file-history.md)).
- **Change feed**: a mount keeps one websocket to the server (`GET /v1/feed`) and subscribes
  the folders it uses. The server sends a line for each change in them, so the mount answers
  those folders from its cache, and changes made elsewhere still show within about 1 s (see
  [The mount](mount.md)).
- **Chunks**: a file over the inline limit (256 KiB by default; smaller files live in
  Postgres) is stored as 4 MiB chunks in S3. A save writes only the chunks it changes; a
  version or a copy shares chunks by reference (see [HTTP API](api.md)).
- **Audit log**: every change is in the audit log (`/v1/changes`). A `/v1/changes` query
  runs under the search time budget (`limits.search_time_budget_ms`, 10 s): a recursive query
  over a huge tree that runs out answers 503 with `Retry-After`; narrow it with `since`,
  `until`, `principal`, `actor`, `op` or a smaller `path`. Each change records the principal
  (the token's `sub`) and the actor (its `act.sub`, else the principal); see
  [Authentication](authentication.md#who-did-what).
