<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/mindmount-dark.svg">
    <img alt="mindmount" src="docs/assets/mindmount-light.svg" width="360">
  </picture>
</p>

<h3 align="center">A shared drive for your AI agents.</h3>

<p align="center">
  Mount your company's knowledge into every agent: <code>grep</code>, <code>ls</code> and
  <code>glob</code>, with permissions and an audit log.
</p>

<p align="center"><i>The file system layer for agent platforms.</i></p>

<!--
Demo recording goes here once it exists: two agents mount the same folder, one sees /finance
and the other does not, and `mindmount history` shows who changed what. No timings, no macOS.
![Two agents mount the same folder; one sees /finance, the other does not](docs/assets/demo.svg)
-->

> **Pre-release.** Interfaces may still change, and there are no release binaries yet: you
> build it from source.

## Why mindmount

Agents are good with files. They `ls`, `grep`, read and write all day. mindmount gives a
whole team of agents one place for those files, with the controls a company needs.

- **Agents already know files.** Mount a folder and any agent, script or tool that reads files
  works on it unchanged.
- **Permissions per folder.** Give a folder to a user, a group or the whole team. An agent
  that may not read `/finance` does not even see it in a listing.
- **Every change on the record.** The audit log says who changed what and when. Turn on
  history for a folder and you can read it, compare it or put it back as it was.
- **Runs on a boring stack.** One server, Postgres and an S3-compatible store. You host it.

## Highlights

<table>
  <tr><td><b>🐧 Linux mount</b></td><td>Mount the files as an ordinary folder on Linux, so agents use <code>ls</code>, <code>cat</code>, <code>grep</code> and editors as usual.</td></tr>
  <tr><td><b>🔐 Folder permissions</b></td><td>Read or read-write access per folder or file, for users, groups or the whole team. A folder you cannot read, with nothing readable inside, is left out of listings.</td></tr>
  <tr><td><b>⏪ File history</b></td><td>Keep every version in the folders you choose. Read, compare or restore a file or a whole folder as it was at any moment in its time window.</td></tr>
  <tr><td><b>📡 Change feed</b></td><td>A mount hears about changes in the folders it uses, so it answers from its cache and still shows other agents' changes within about a second.</td></tr>
  <tr><td><b>🧩 Large files</b></td><td>Big files are stored in pieces. A save sends and stores only the parts that changed, and <code>cp</code> copies a file without moving its bytes.</td></tr>
  <tr><td><b>🏢 Many teams, one server</b></td><td>Each team (tenant) is kept apart by the database itself, with Postgres row-level security.</td></tr>
</table>

## Feature & Status

✅ Available · 🧪 Preview · 🗓️ Planned

| Feature | Status | Feature | Status |
|---|---|---|---|
| Linux mount (FUSE) | ✅ Available | macOS mount | 🗓️ Planned |
| Folder and file permissions (ACLs) | ✅ Available | Audit log | ✅ Available |
| File history and restore | ✅ Available | Point-in-time folder views | ✅ Available |
| Many tenants (row-level security) | ✅ Available | Change feed for mounts | ✅ Available |
| Large-file saves that send only changes | ✅ Available | Chunked storage | ✅ Available |
| Copy by reference (`cp`) | ✅ Available | `grep` and `glob` on the server | ✅ Available |
| HTTP API with OpenAPI document | ✅ Available | `mindmount` CLI | ✅ Available |
| Safe retries (idempotency keys) | ✅ Available | Several servers behind a load balancer | ✅ Available |
| Postgres and S3-compatible storage | ✅ Available | Mount as a sidecar, Kubernetes layout | ✅ Available |
| Who did what (acting agent in the log) | 🗓️ Planned | Source sync (Notion, Google Drive, …) | 🗓️ Planned |
| Helm chart and safe deploys | 🗓️ Planned | Release packages (binaries, images) | 🗓️ Planned |

- A folder you cannot read, with nothing readable inside, is left out of listings.
- File history is off until an admin turns it on for a folder, with a time window of 1 to 365 days.
- S3-compatible storage is tested with RustFS.
- The Kubernetes layout is an example pod spec in [the docs](docs/guide/deploy/kubernetes.md), not a chart.

## Quickstart

You need Docker with Compose. Get the code and run everything from the repo root.

### 1. Store and find files (no mount)

```bash
docker compose up -d        # Postgres, S3 (RustFS), migrations and the server, built from source
curl -T Cargo.toml localhost:7070/v1/files/docs/cargo.toml
curl localhost:7070/v1/files/docs/cargo.toml
curl 'localhost:7070/v1/list?path=/docs'
```

With a Rust toolchain, the CLI does the same and more:

```bash
cargo run -p mindmount-cli -- ls /docs
cargo run -p mindmount-cli -- grep -i workspace /docs
```

This stack runs in **open mode**: every request without an identity runs as the tenant's
root. It is for your own machine only. [Authentication](docs/guide/authentication.md) covers real tokens.

### 2. Two agents, one folder

The [playground](docker/playground/README.md) runs the server and a Linux box that mounts,
all in containers, so this works on macOS too. Start it and mint two tokens:

```bash
pg() { docker compose -f docker/playground/docker-compose.yaml "$@"; }
pg up -d --build --wait
pg run --rm token admin "fs:read fs:write fs:admin"
pg run --rm token research-agent
pg exec box bash
```

In the box, mount once per agent, keep a folder for the admin, and look:

```bash
mount.sh admin && mount.sh research-agent
mkdir /mnt/admin/finance && echo "Q3 numbers" > /mnt/admin/finance/q3.md
sync /mnt/admin/finance/q3.md
as.sh admin acl set /finance          # no entries: admins only

ls /mnt/research-agent                # no finance/ here
as.sh admin history -r /              # who changed what
```

[Two agents, one folder](docs/guide/tutorial-two-agents.md) goes further: roles, file history, and
the same walkthrough on a Linux host without containers.

## How it works

```mermaid
flowchart LR
  A1[Agent with files] --> M[mindmount mount<br/>Linux, FUSE]
  A2[Script] --> C[mindmount CLI]
  A3[Your platform] -->|HTTP| S
  M -->|HTTP| S
  C -->|HTTP| S
  S -.->|change feed| M
  S[mindmount server<br/>tokens, permissions, audit log, history] --> P[(Postgres<br/>metadata, small files, log)]
  S --> B[(S3-compatible store<br/>file content)]
```

- The **server** owns the files and offers one HTTP API. It stores no users: it trusts tokens
  (JWTs) from the sign-in services you name. A token says which tenant, who, which groups and,
  if you like, which folders.
- **Permissions** sit on folders and files. The nearest one above a file decides.
- The **audit log** records every change. **File history** keeps versions in the folders where
  you turn it on.
- The **mount** keeps one connection open to hear about changes (the **change feed**), so it
  can answer from its cache instead of asking the server again.
- Three ways in: the mount, the `mindmount` CLI and the HTTP API. Give each agent its own token,
  and the log tells them apart.

[Concepts](docs/guide/concepts.md) explains each piece.

## How it compares

|  | mindmount | Local disk | S3 bucket | git | [AgentFS](https://github.com/tursodatabase/agentfs) (Turso) |
|---|---|---|---|---|---|
| Built for | A team of agents sharing files | One machine | Objects for any app | Code that people review and merge | One agent's state |
| Where data lives | Postgres and an S3-compatible store | The machine's disk | The bucket | A repository in every clone | One SQLite database file |
| Used as a folder | Mount on Linux (macOS planned) | Yes | Through third-party tools | A checkout | Mount on Linux and macOS |
| Other access | HTTP API, CLI | Local programs | S3 API | git commands | SDKs (TypeScript, Python, Rust), CLI |
| Permissions | Per folder or file, per user, group or tenant | Unix users and modes | Bucket and IAM policies | Per repository, set by the hosting service | Each agent works in its own database file |
| Record of changes | Audit log of every change | None | Access logs, depending on the provider | Commits, with their author | Tool calls and file operations, queried with SQL |
| History | Versions per folder, folder views and restores at any moment in a window | None | Versions per object | Every commit | Snapshots by copying the database file |

Unlike git, a save in mindmount lands as it happens, with no commit or merge step.

**Does it run on macOS?** The server and the CLI do. A macOS mount is planned (see
[Feature & Status](#feature--status)); until then, mount inside a Linux container, as the
playground does.

## Status and limitations

- **Pre-release.** Interfaces may change. There are no release binaries or published images
  yet; build from source.
- **The mount is not a local disk.** No executable bits (run scripts with their interpreter),
  no hard links, and a save that loses a race with another writer fails rather than making a
  conflict copy. Some cache and editor-swap names, such as `__pycache__` and `*.swp`, are
  refused. See the [mount limitations](docs/guide/mount.md#limitations).
- **Open mode is for local use only.** Never expose it.

## Docs

- [Two agents, one folder](docs/guide/tutorial-two-agents.md): a guided first run
- [Concepts](docs/guide/concepts.md): folders, permissions, links, history, the change feed
- [The mount](docs/guide/mount.md), with its [settings](docs/guide/mount.md#mount-settings) and [limitations](docs/guide/mount.md#limitations)
- [CLI](docs/guide/cli.md) and [HTTP API](docs/guide/api.md)
- [File history](docs/guide/file-history.md)
- [Authentication](docs/guide/authentication.md)
- [Configuration and production setup](docs/guide/production.md)
- [The mount as a sidecar](docs/guide/deploy/sidecar.md) and [on Kubernetes](docs/guide/deploy/kubernetes.md)
- [All docs](docs/guide/README.md)

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for how to build and test.
