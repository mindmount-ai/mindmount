# CLI

The `mindmount` command: every `/v1` operation from a terminal. Back to the [docs index](README.md).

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

**Search and history** (`history` needs `fs:history`; `show` and `diff` need `fs:versions`; `restore` needs `fs:versions` and `fs:write`; see [File history](file-history.md))

| Command | Route | Meaning |
|---|---|---|
| `grep [-i] [-F] [-l] [-c] [--include <glob>] <pattern> <path>` | `POST /v1/grep` | Search file contents. |
| `glob <pattern> <path>` | `POST /v1/glob` | Find paths by glob. |
| `history [-r] [-n <limit>] [--principal <name>] [--actor <name>] <path>` | `GET /v1/versions`, or `GET /v1/changes` | The versions of the file now at the path, following renames; for a folder (or with `-r`) the change log, with a notice when it is empty. `--principal` or `--actor` always lists the change log, also for a file. The who-column prints `alice`, or `alice via claude-code` when the actor differs from the principal; `--json` prints both fields. |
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
