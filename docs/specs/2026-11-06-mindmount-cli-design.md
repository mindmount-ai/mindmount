# mindmount CLI: full API coverage

**Status:** design approved by the user on 2026-11-06; revised after a spec review on 2026-11-07 (`cat` reads with `GET`, `read-batch` out of scope, `settings set` merges, usage errors stay clap text); implemented 2026-11-07 (plan docs/plans/2026-11-07-mindmount-cli-full-api.md).

## Goal

Make the `mindmount` CLI cover the `/v1` API, so a person or an agent can do from a shell
everything the server offers, including administration (ACLs, links, anchors, tenant
settings). Agents parse CLI output, so every command can also print the server's JSON.

Today the CLI covers 9 of the 22 routes (`ls`, `cat`, `put`, `mv`, `rm`, `grep`, `glob`,
`log`), and the client library has no method for the admin routes. Admin work needs raw
HTTP calls.

## Scope

In scope:

- a typed `mindmount-client` method for every route the client lacks;
- the CLI commands below, all printing through one output interface;
- a global `--json` flag;
- tests and a README CLI section.

Out of scope:

- `POST /v1/write-batch` and `POST /v1/read-batch`: bulk routes for programs. `put` and
  `cat` cover a shell. `read-batch` cannot read a past version and returns no content for
  blob files, so `cat` on top of it would need special cases. A bulk subtree read
  (`cat -r <prefix>`) can be a later feature.
- Splitting `mindmount` into separate server, mount and CLI binaries (a later task).
- The playground: moving it to the production `mount` image and replacing `curl` in
  `grant.sh`/`lock.sh` with `mindmount acl` is the next task, built on this one.
- The README's wrong "a new tenant's root carries no ACL entries" sentence (backlog).
- `serve`, `migrate`, `keys`, `token` and `mount` keep their behaviour. They do not
  talk to the file API, and `--json` does not apply to them.

## Commands

`*` marks a command that exists today. Paths are absolute mindmount paths (`FsPath`).
Every command accepts the global connection options (`--server`, `--token`, `--token-file`, `--tenant`)
and `--json`. `--token-file` (`MINDMOUNT_TOKEN_FILE`) conflicts with `--token` / `MINDMOUNT_TOKEN`.

### Files and folders

| Command | Route | Notes |
|---|---|---|
| `ls <path>`\* | `GET /v1/list` | All pages, as today. |
| `stat <path>` | `GET /v1/stat` | The entry's metadata, including its `metadata` JSON. |
| `tree <path> [-L <depth>] [--per-dir <n>] [-n <limit>]` | `GET /v1/tree` | |
| `cat <path>...`\* | `GET /v1/files/{path}` | One request per path, in order (see "cat"). |
| `put <local\|-> <path>`\* | `PUT /v1/files/{path}` | From a local file, hashes it first (a second read) and sends the expected `x-mindmount-content-hash`, so a file changed while it uploads is refused (`422 content_mismatch`); from standard input it sends none. |
| `hash <local\|->...` | none | The content hash of local files, as the server computes it (see "hash"). |
| `edit <path> --old <text> --new <text> [--all] [--if-version <v>]` | `POST /v1/edit` | Replaces `old` once, or every occurrence with `--all`. |
| `mv [--overwrite] <from> <to>`\* | `POST /v1/move` | |
| `rm <path>`\* | `DELETE /v1/files/{path}` | One file. |
| `rm -r <path>` | `POST /v1/delete-folder` | A folder and everything under it, in one request. |
| `meta set <path> <json> [--if-version <v>]` | `PATCH /v1/metadata` | Reading is `stat`. |
| `lookup (--id <uuid> \| --key <external key>)...` | `POST /v1/lookup` | |

### Search and history

| Command | Route |
|---|---|
| `grep`\* (flags unchanged) | `POST /v1/grep` |
| `glob <pattern> <path>`\* | `POST /v1/glob` |
| `history [-r] [-n <limit>] <path>` | `GET /v1/versions`, or `GET /v1/changes` |
| `show <path> --at <rev>` | `GET /v1/files/{path}?at=`, or `GET /v1/list?at=` |
| `diff <path> --at <rev> [--to <rev>]` | two reads |
| `restore <path> --at <rev> [--to <path>] [--overwrite] [--if-match <etag> \| --if-unchanged-since <change>]` | `POST /v1/restore` |

`<rev>` is a change id or an RFC 3339 timestamp (`at`). `history` follows the file now at the
path through its versions (renames included); for a folder, or with `-r`, it prints the change
log, and one notice on stderr when the log is empty. `show` prints a file's content as it was (to
stdout, bypassing `Output` like `cat`) or a folder's listing in `ls` columns. `diff` prints a
unified line diff for text and "binary files differ" otherwise; the second moment defaults to the
file now; exit 0 when the same, 1 when they differ, 2 on an error. `restore` prints what was
written, returned and deleted; `--overwrite` is for a file only. Needs `fs:history` (`history`)
or `fs:versions` (`show`, `diff`, `restore`, with `fs:write` for `restore`).

### Administration

All of these need `fs:admin`, except `acl readable`, which needs only `fs:read`.

| Command | Route | Notes |
|---|---|---|
| `ln [--traverse] <target> <link>` | `POST /v1/links` | Argument order as Unix `ln`: target first. |
| `ln -d <link>` | `DELETE /v1/links` | |
| `acl get <path>` | `GET /v1/acl` | The carrier (the path itself or the nearest ancestor with an ACL), whether it is explicit, and its entries. |
| `acl set <path> [<entry>...]` | `PUT /v1/acl` | Replaces the path's entries. No entries: admin only. |
| `acl clear <path>` | `DELETE /v1/acl` | The path inherits its parent's ACL again. |
| `acl readable` | `GET /v1/acl/readable-ids` | The ACL carriers the caller can read. |
| `anchor set <path> --history on\|off\|inherit [--window-days <n>]` | `PUT /v1/anchors` | `--history` is required. `inherit` takes the policy of the folder above, which also turns off an `on`. `--window-days` (1 to 365, 30 if not given) only with `on`. |
| `anchor ls <path>` | `GET /v1/anchors` | Each anchor at or below the path: policy, window, start, versions, bytes. |
| `anchor purge <path> [--before <rev>] [--yes]` | `POST /v1/history/purge` | Shows the `dry_run` count and asks `y/N`; `--yes` skips; a non-terminal stdin without `--yes` refuses. |
| `anchor rm <path>` | `DELETE /v1/anchors` | |
| `settings get` | `GET /v1/tenant/settings` | |
| `settings set <key>=<value>...` | `GET`, then `PUT /v1/tenant/settings` with `If-Match` | Changes only the named keys (see "settings set"). |

### ACL entry syntax

An entry is `<principal>=<access>`:

- principal: `user:<id>`, `group:<id>`, or `tenant:*`;
- access: `r` (read) or `rw` (read and write).

Examples: `user:bob=rw`, `group:eng=r`, `tenant:*=rw`. Anything else (`user:=r`,
`tenant:acme=r`, `user:bob=w`) is rejected before any request, with a message showing
the expected form. `w` alone is not offered: a write needs read (the server resolves the
path first), so write-only would only produce `not_found`.

### settings set

A `PUT` of `TenantSettings` replaces every setting: an omitted key reverts to the server
default. Sending only the named keys would silently reset the others, and resetting
`inline_max_bytes` would change where new files are stored. So `settings set`:

1. reads the current settings and their `ETag` (`GET`);
2. changes only the named keys; `<key>=default` clears that override;
3. writes the result (`PUT` with `If-Match`) and prints it.

Keys are the `TenantSettings` fields. An unknown key or a value that does not parse is a
usage error, before any request. When another admin changes the settings between the `GET`
and the `PUT`, the `PUT` is refused (`412`) and `settings set` starts again from step 1, at
most 3 rounds (`Client::update_tenant_settings`): the named keys are absolute values, so
re-applying them on top of the other change keeps both.

## Output

### The interface

Every command returns a value that implements one CLI trait:

```rust
/// What a command produced. `--json` prints it as JSON; otherwise `text` writes the
/// human form. Commands never write to stdout themselves.
pub trait Output: Serialize {
    fn text(&self, out: &mut dyn Write) -> io::Result<()>;
}
```

One printer, called from `main`, owns stdout and is the only code that reads `--json`:

- `--json`: `serde_json` of the value, one document, then a newline;
- otherwise: `text`.

Rules:

- **The server's types are the outputs.** `AclResponse`, `TreeResponse`, `EntryMeta`,
  `VersionsResponse` and the rest already implement `Serialize`; the CLI implements
  `Output` for them (the trait is the CLI's, so this is allowed). `--json` therefore
  prints the API's own shape, documented by `/v1/openapi.json`, and there is no second
  schema to maintain.
- **Commands whose route returns no body** (`rm`, `acl clear`, `ln -d`, `anchor rm`)
  return a small CLI struct naming what happened, for example `{"deleted": "/a.txt"}`,
  so `--json` always prints a JSON document.
- **Text form:** one record per line, tab-separated fields, as `ls` and `history` print
  today. Existing commands keep their current text output. Text output prints a control
  character in a name as its escape (`\n`, `\u{1b}`), so one record stays one line;
  `--json` has the exact names.
- **Truncated results** (`grep`, `glob`, `tree`, `history`): the JSON carries the server's
  `truncated_reason` / `complete` / `next_cursor` fields. The text form prints the records
  on stdout and one note on stderr, as `grep` and `history` do today.
- **`--json` changes only the printing, never the request.** A command sends the same
  requests with and without it.

### cat

`cat` sends one `GET /v1/files/{path}` per path, in the order given.

- **Text mode** streams each file's bytes to stdout, one after the other, as Unix `cat`
  does. File content is not a response and may be binary, so it bypasses `Output`.
- **`--json`** prints, per file, what the `GET` itself returned, so every field describes
  exactly the bytes read:

  ```json
  {"path": "/notes/plan.txt", "etag": "\"...\"", "media_type": "text/plain",
   "size_bytes": 11, "content": "first plan\n"}
  ```

  `etag` and `media_type` come from the `ETag` and `Content-Type` headers; `size_bytes`
  is the number of bytes read. Content that is not valid UTF-8 is given as `content_base64`
  in place of `content`. One path prints one object; several paths print an array. The
  full entry (version, times, author, `metadata`) is `stat`'s job: a second request could
  describe a different version than the bytes read.
- **A path that fails** (not found, a folder, no access) prints its error to stderr; the
  other paths are still printed, and the exit status is 1, as Unix `cat` does. With
  `--json`, the array holds the files that were read and stderr holds the errors.

### hash

`mindmount hash <local file>...` prints `<hash>  <file>` per file, the `sha256sum` layout; `-`
reads standard input. The hash is the Dropbox content hash the server stores as
`content_hash` (the SHA-256 of each 4 MiB block, then of those digests), so a local file can be
compared with a stored one without downloading it; it is not the file's `sha256sum`. It sends
no request. A file that cannot be read is reported on stderr, the rest are still hashed, and
the command exits 1. Names are printed as given, unescaped (unlike the "Text form" rule, and
unlike `sha256sum`, which escapes them): a name with a newline breaks the line layout.

**`content_hash` in outputs.** The API's `content_hash` (lowercase hex) replaces
`content_sha256` in every output that carries an entry, a change or a version: `--json` prints
the API's shape, and `stat`'s text form has a `content_hash` line.

### grep

`grep` streams NDJSON from the server today. It collects the lines into one value
(matches plus the summary) and prints that. Server-side limits bound the size.

## Errors and exit codes

- An error goes to stderr and the process exits with status 1.
  - Text: `<code>: <message>` for a server error (for example
    `not_found: /docs/a.txt`), otherwise `error: <message>`.
  - `--json`: the server's `ApiError` body when there is one; otherwise
    `{"code": "client_error", "message": "..."}`.
- A closed stdout (`| head`) is not an error: the command stops quietly and exits 0.
- Usage errors (bad flags, a bad ACL entry, an unknown settings key) are found before any
  request. They print clap's text, also with `--json`, and exit with status 2, clap's
  default. A caller tells them apart by the exit status; serializing them would mean
  wrapping clap's error handling for little gain.
- Writes keep the client's existing retries with backoff and idempotency keys.

## Client library

`mindmount-client` gains one method per missing route, beside the existing ones and in the
same style (typed request and response from `mindmount-proto`, the existing retry
classes):

- `tree`, `versions`, `restore`, `delete_folder`, `set_metadata`, `lookup`;
- `read_at` (a file at a change id);
- `acl`, `set_acl`, `clear_acl`, `readable_ids`;
- `put_anchor`, `delete_anchor`;
- `create_link`, `delete_link`;
- `tenant_settings`, `set_tenant_settings`.

`stat` and `edit` exist already. `read_at` returns the response like `read_response`
does, so `cat` can stream it and read its headers.

## Code layout

- `crates/mindmount-cli/src/output.rs`: the `Output` trait, the printer, error printing,
  and the small result structs.
- `crates/mindmount-cli/src/commands/`: one module per command group (`files`, `search`,
  `history`, `admin`) instead of growing `mod.rs`; `acl` entry parsing in its own module
  with unit tests.
- Commands return `anyhow::Result<Box<dyn Output>>` (or an enum, if dyn proves awkward
  with `Serialize`; the plan decides).

## Testing

- **Client methods:** `crates/mindmount-server/tests/it/client.rs`, which already runs the
  client against a real server. One test per new method, including an `fs:admin` refusal
  for the admin routes.
- **CLI end to end:** a new `crates/mindmount-cli/tests/it` binary (the crate's single
  integration-test binary). It starts a testkit server and runs the built `mindmount`
  binary:
  - every command once, text and `--json`;
  - every `--json` output parses as JSON, and request errors with `--json` parse too;
  - exit codes 0, 1, and 2 for usage errors (clap text, also with `--json`);
  - `cat`: two paths print both in order; one missing path prints the other, its error
    on stderr, and exits 1; a non-UTF-8
    file gives `content_base64`;
  - `settings set` of one key keeps the other keys' values; `key=default` clears one;
  - the ACL flow: `acl set /secret` with no entries hides it from a non-admin token,
    `acl set /secret user:bob=r` lets bob read but not write, `acl clear` restores
    inheritance;
  - `rm -r` deletes a tree in one request.
- **Unit tests:** each `Output` text form, ACL entry parsing (valid and invalid forms),
  `settings set` key parsing and merging (`default` clears, others kept), and the `cat`
  JSON object (`content` versus `content_base64`).
- The workspace stays green after every task: fmt, clippy with `-D warnings`,
  `cargo test --workspace`, and `docker/dev/linux-check.sh` (the CLI builds with the
  `mount` feature there).

## Docs

- README: a "CLI" section with the command tables, the ACL entry syntax, `--json`, and the
  exit codes. The `PUT /v1/acl` mention in "Development tokens" points to `mindmount acl`.
- `CLAUDE.md`: no change (commands and conventions are unchanged).
