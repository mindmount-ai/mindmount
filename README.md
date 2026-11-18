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

> **Pre-release.** mindmount works today on Linux. Interfaces may still change, and there are
> no release binaries yet: you build it from source.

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

## What's in it

<table>
  <tr><th>Feature</th><th>What it does</th><th>Status</th></tr>
  <tr><td><b>🐧 Linux mount</b></td><td>Shows the files as an ordinary folder (FUSE), so agents use <code>ls</code>, <code>cat</code>, <code>grep</code> and editors as usual.</td><td>✅</td></tr>
  <tr><td><b>🔐 Folder permissions</b></td><td>Read or read-write access per folder or file, for users, groups or the whole team. A folder you cannot read, with nothing readable inside, is left out of listings.</td><td>✅</td></tr>
  <tr><td><b>📜 Audit log</b></td><td>Every change is recorded with who made it, when, and on which path.</td><td>✅</td></tr>
  <tr><td><b>⏪ File history</b></td><td>Keep every version of the files in the folders you choose. Read, list, compare or restore a file or a whole folder as it was at any moment in its time window.</td><td>✅</td></tr>
  <tr><td><b>🏢 Many teams, one server</b></td><td>Each team (tenant) is kept apart by the database itself, with Postgres row-level security.</td><td>✅</td></tr>
  <tr><td><b>📡 Change feed</b></td><td>A mount hears about changes in the folders it uses, so it answers from its cache and still shows other agents' changes within about a second.</td><td>✅</td></tr>
  <tr><td><b>🧩 Large files</b></td><td>Big files are stored in pieces. A save sends and stores only the parts that changed, and old versions share the parts they have in common.</td><td>✅</td></tr>
  <tr><td><b>📋 Copy without copying</b></td><td><code>cp</code> on the mount copies a whole file by reference: no bytes move.</td><td>✅</td></tr>
  <tr><td><b>🔎 Search on the server</b></td><td><code>grep</code> and <code>glob</code> run where the files are, through the API and the CLI.</td><td>✅</td></tr>
  <tr><td><b>🌐 HTTP API and CLI</b></td><td>Every operation over one HTTP API, described by an OpenAPI document, and the <code>mindmount</code> command for all of it.</td><td>✅</td></tr>
  <tr><td><b>⚖️ Several servers</b></td><td>Run several copies of the server behind a load balancer on one database and one bucket.</td><td>✅</td></tr>
  <tr><td><b>🗄️ Postgres and S3</b></td><td>Small files and all metadata in Postgres, file content in an S3-compatible store (tested with RustFS).</td><td>✅</td></tr>
  <tr><td><b>🍎 macOS mount</b></td><td>Mount a folder on a Mac. Today, use a Linux container or the CLI.</td><td>TBD</td></tr>
  <tr><td><b>🕵️ Who did what</b></td><td>Record which agent acted for which person, in the audit log and the history.</td><td>TBD</td></tr>
  <tr><td><b>🔄 Source sync</b></td><td>Bring in Notion, Google Drive and other sources, each item keeping the source's access rules.</td><td>TBD</td></tr>
  <tr><td><b>⛵ Helm and safe deploys</b></td><td>A Helm chart, and a server that refuses to start before its database is migrated.</td><td>TBD</td></tr>
  <tr><td><b>📦 Release packages</b></td><td>Ready-made binaries and container images, so you no longer build from source.</td><td>TBD</td></tr>
</table>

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
root. It is for your own machine only. [Authentication](docs/authentication.md) covers real tokens.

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

[Two agents, one folder](docs/tutorial-two-agents.md) goes further: roles, file history, and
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

[Concepts](docs/concepts.md) explains each piece.

## FAQ

**Why not a folder on the local disk?** A local folder belongs to one machine. mindmount gives
many agents, on many machines, the same files, with permissions, an audit log and history.

**Why not a plain S3 bucket?** A bucket stores objects. mindmount adds folders, per-folder
permissions, `grep` and `glob` on the server, history, and a mount that agents can use as a
normal folder. It keeps file content in a bucket of yours.

**Why not git?** Git suits code that people review and merge. mindmount suits shared files that
agents read and write all day: saves land as they happen, with no commits or merges, and permissions
work per folder.

**How is it different from AgentFS?** [AgentFS](https://github.com/tursodatabase/agentfs) by
Turso keeps one agent's files, key-value state and tool-call record in a single SQLite
database file, with SDKs for TypeScript, Python and Rust, a CLI, and mounts on Linux and macOS.
mindmount is a server that many agents and teams share: files live in Postgres and S3,
with permissions per folder, tenants and an audit log. AgentFS fits one agent's portable
state; mindmount fits a drive that a whole team of agents shares.

**Does it run on macOS?** The server and the CLI do. The mount is Linux only for now; on a Mac,
mount inside a Linux container, as the playground does.

## Status and limitations

- **Pre-release.** Interfaces may change. There are no release binaries or published images
  yet; build from source.
- **Linux mount only.** No macOS or Windows mount yet.
- **The mount is not a local disk.** No executable bits (run scripts with their interpreter),
  no hard links, and a save that loses a race with another writer fails rather than making a
  conflict copy. Some cache and editor-swap names, such as `__pycache__` and `*.swp`, are
  refused. See the [mount limitations](docs/mount.md#limitations).
- **Open mode is for local use only.** Never expose it.

## Docs

- [Two agents, one folder](docs/tutorial-two-agents.md): a guided first run
- [Concepts](docs/concepts.md): folders, permissions, links, history, the change feed
- [The mount](docs/mount.md), with its [settings](docs/mount.md#mount-settings) and [limitations](docs/mount.md#limitations)
- [CLI](docs/cli.md) and [HTTP API](docs/api.md)
- [File history](docs/file-history.md)
- [Authentication](docs/authentication.md)
- [Configuration and production setup](docs/production.md)
- [The mount as a sidecar](docs/deploy/sidecar.md) and [on Kubernetes](docs/deploy/kubernetes.md)
- [All docs](docs/README.md)

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for how to build and test.
