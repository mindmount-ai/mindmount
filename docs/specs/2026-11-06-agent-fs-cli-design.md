# agent-fs CLI: full API coverage

**Status:** design approved by the user on 2026-11-06; spec awaiting review.

## Goal

Make the `agent-fs` CLI cover the `/v1` API, so a person or an agent can do from a shell
everything the server offers, including administration (ACLs, links, anchors, tenant
settings). Agents parse CLI output, so every command can also print the server's JSON.

Today the CLI covers 9 of the 22 routes (`ls`, `cat`, `put`, `mv`, `rm`, `grep`, `glob`,
`log`), and the client library has no method for the admin routes. Admin work needs raw
HTTP calls.

## Scope

In scope:

- a typed `agent-fs-client` method for every route the client lacks;
- the CLI commands below, all printing through one output interface;
- a global `--json` flag;
- tests and a README CLI section.

Out of scope:

- `POST /v1/write-batch`: it serves programs writing many files at once; `put` covers a
  shell.
- Splitting `agent-fs` into separate server, mount and CLI binaries (a later task).
- The playground: moving it to the production `mount` image and replacing `curl` in
  `grant.sh`/`lock.sh` with `agent-fs acl` is the next task, built on this one.
- The README's wrong "a new tenant's root carries no ACL entries" sentence (backlog).
- `serve`, `migrate`, `keys`, `token` and `mount` keep their behaviour. They do not
  talk to the file API, and `--json` does not apply to them.

## Commands

`*` marks a command that exists today. Paths are absolute agent-fs paths (`FsPath`).
Every command accepts the global connection options (`--server`, `--token`, `--tenant`)
and `--json`.

### Files and folders

| Command | Route | Notes |
|---|---|---|
| `ls <path>`\* | `GET /v1/list` | All pages, as today. |
| `stat <path>` | `GET /v1/stat` | The entry's metadata, including its `metadata` JSON. |
| `tree <path> [-L <depth>] [--per-dir <n>] [-n <limit>]` | `GET /v1/tree` | |
| `cat <path>`\* | `GET /v1/files/{path}` | Streams the bytes (see "Output"). |
| `cat --at <change_id> <path>` | `GET /v1/files/{path}?at_change=` | A snapshot of the file. |
| `cat <path> <path>...` | `POST /v1/read-batch` | Two or more paths: one request. |
| `put <local\|-> <path>`\* | `PUT /v1/files/{path}` | |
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
| `log [-r] [-n <limit>] <path>`\* | `GET /v1/changes` |
| `versions <path>` | `GET /v1/versions` |
| `restore <change_id> [--to <path>] [--if-version <v>]` | `POST /v1/restore` |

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
| `anchor set <path> [--snapshots on\|off\|inherit]` | `PUT /v1/anchors` | Default `inherit`. |
| `anchor rm <path>` | `DELETE /v1/anchors` | |
| `settings get` | `GET /v1/tenant/settings` | |
| `settings set <key>=<value>...` | `PUT /v1/tenant/settings` | Keys as in `TenantSettings`; an unknown key is a usage error. |

### ACL entry syntax

An entry is `<principal>=<access>`:

- principal: `user:<id>`, `group:<id>`, or `tenant:*`;
- access: `r` (read) or `rw` (read and write).

Examples: `user:bob=rw`, `group:eng=r`, `tenant:*=rw`. Anything else (`user:=r`,
`tenant:acme=r`, `user:bob=w`) is rejected before any request, with a message showing
the expected form. `w` alone is not offered: a write needs read (the server resolves the
path first), so write-only would only produce `not_found`.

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
- **Text form:** one record per line, tab-separated fields, as `ls` and `log` print
  today. Existing commands keep their current text output.
- **Truncated results** (`grep`, `glob`, `tree`, `log`, `read-batch`): the JSON carries the
  server's `truncated_reason` / `complete` / `next_cursor` fields. The text form prints the
  records on stdout and one note on stderr, as `grep` and `log` do today.

### Exceptions

- **`cat <path>`** writes the file's bytes in text mode: file content is not a response,
  and it may be binary. With `--json`, a single `cat` reads through `read-batch` and
  prints that item (`path`, `meta`, `content`), like the multi-path form.
- **`grep`** streams NDJSON from the server today. It collects the lines into one value
  (matches plus the summary) and prints that. Server-side limits bound the size.

## Errors and exit codes

- An error goes to stderr and the process exits with status 1.
  - Text: `<code>: <message>` for a server error (for example
    `not_found: /docs/a.txt`), otherwise the client error's message.
  - `--json`: the server's `ApiError` body when there is one; otherwise
    `{"code": "client_error", "message": "..."}`.
- Usage errors (bad flags, a bad ACL entry, an unknown settings key) exit with status 2,
  clap's default.
- Writes keep the client's existing retries with backoff and idempotency keys.

## Client library

`agent-fs-client` gains one method per missing route, beside the existing ones and in the
same style (typed request and response from `agent-fs-proto`, the existing retry
classes):

- `tree`, `versions`, `restore`, `delete_folder`, `set_metadata`, `lookup`;
- `read_at` (a file at a change id);
- `acl`, `set_acl`, `clear_acl`, `readable_ids`;
- `put_anchor`, `delete_anchor`;
- `create_link`, `delete_link`;
- `tenant_settings`, `set_tenant_settings`.

`stat`, `edit` and `read_batch_page` exist already.

## Code layout

- `crates/agent-fs-cli/src/output.rs`: the `Output` trait, the printer, error printing,
  and the small result structs.
- `crates/agent-fs-cli/src/commands/`: one module per command group (`files`, `search`,
  `history`, `admin`) instead of growing `mod.rs`; `acl` entry parsing in its own module
  with unit tests.
- Commands return `anyhow::Result<Box<dyn Output>>` (or an enum, if dyn proves awkward
  with `Serialize`; the plan decides).

## Testing

- **Client methods:** `crates/agent-fs-server/tests/it/client.rs`, which already runs the
  client against a real server. One test per new method, including an `fs:admin` refusal
  for the admin routes.
- **CLI end to end:** a new `crates/agent-fs-cli/tests/it` binary (the crate's single
  integration-test binary). It starts a testkit server and runs the built `agent-fs`
  binary:
  - every command once, text and `--json`;
  - every `--json` output parses as JSON, and errors with `--json` parse too;
  - exit codes 0, 1, 2;
  - the ACL flow: `acl set /secret` with no entries hides it from a non-admin token,
    `acl set /secret user:bob=r` lets bob read but not write, `acl clear` restores
    inheritance;
  - `rm -r` deletes a tree in one request; `cat a b` uses `read-batch`.
- **Unit tests:** each `Output` text form, ACL entry parsing (valid and invalid forms),
  `settings set` key parsing.
- The workspace stays green after every task: fmt, clippy with `-D warnings`,
  `cargo test --workspace`, and `docker/dev/linux-check.sh` (the CLI builds with the
  `mount` feature there).

## Docs

- README: a "CLI" section with the command tables, the ACL entry syntax, `--json`, and the
  exit codes. The `PUT /v1/acl` mention in "Development tokens" points to `agent-fs acl`.
- `CLAUDE.md`: no change (commands and conventions are unchanged).
