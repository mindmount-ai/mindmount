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

> **Pre-release:** interfaces may still change.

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
  <tr><td><b>🐧 Linux and macOS mount</b></td><td>Mount the files as an ordinary folder on Linux (FUSE) or macOS (a local NFS server, nothing to install), so agents use <code>ls</code>, <code>cat</code>, <code>grep</code> and editors as usual.</td></tr>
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
| Linux mount | ✅ Available | macOS mount | 🧪 Preview |
| Permissions | ✅ Available | Audit log | ✅ Available |
| File history | ✅ Available | Large files | ✅ Available |
| Many tenants | ✅ Available | Change feed | ✅ Available |
| HTTP API and CLI | ✅ Available | [Helm charts](docs/guide/deploy/kubernetes.md) | ✅ Available |
| [Release packages](#install) | ✅ Available | | |

- A folder you cannot read, with nothing readable inside, is left out of listings.
- File history is off until an admin turns it on for a folder, with a time window of 1 to 365 days.

## Install

Each release has the `mindmount` binary (the CLI and the mount) for Linux and macOS, and two
images. Pick your target: `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`,
`aarch64-apple-darwin` or `x86_64-apple-darwin`.

```bash
target=x86_64-unknown-linux-gnu
base=https://github.com/mindmount-ai/mindmount/releases/latest/download   # or releases/download/vX.Y.Z
curl -fL -O "$base/mindmount-$target.tar.gz" -O "$base/SHA256SUMS"
sha256sum -c SHA256SUMS --ignore-missing     # on macOS: shasum -a 256 -c SHA256SUMS --ignore-missing
tar -xzf "mindmount-$target.tar.gz"
sudo install "mindmount-$target/mindmount" /usr/local/bin/
mindmount --version
```

- **Linux:** glibc 2.35 or later (Ubuntu 22.04+, Debian 12+) and the `ca-certificates`
  package; the mount also needs `fuse3`.
- **macOS:** the binary is not signed yet, so download it with `curl` as above; a browser
  download is blocked by Gatekeeper. The mount needs nothing installed
  ([The mount on macOS](docs/guide/macos.md)).

The server ships as an image only. Both images are for amd64 and arm64, tagged with the
version and `latest` (pin the version in production):

```bash
docker pull ghcr.io/mindmount-ai/mindmount-server:latest   # the server
docker pull ghcr.io/mindmount-ai/mindmount:latest          # the CLI and the mount
```

[Configuration and production setup](docs/guide/production.md) and the
[Helm chart](docs/guide/deploy/kubernetes.md) cover running the server for real.

## Quickstart

You need Docker with Compose. The stack below uses the published server image; get the code
(or just `docker-compose.yaml`) and run it from the repo root.

### 1. Store and find files (no mount)

```bash
docker compose up -d        # Postgres, S3 (RustFS), migrations and the server
echo "hello from mindmount" > hello.md
curl -T hello.md localhost:7070/v1/files/docs/hello.md
curl localhost:7070/v1/files/docs/hello.md
curl 'localhost:7070/v1/list?path=/docs'
```

With the [`mindmount` binary](#install), the CLI does the same and more:

```bash
mindmount ls /docs
mindmount grep -i hello /docs
```

Working on mindmount itself? Build the server from your checkout instead:
`docker compose -f docker-compose.yaml -f docker-compose.build.yaml up -d --build`.

This stack runs in **open mode**: every request runs as the tenant's root. It is for your
own machine only. [Authentication](docs/guide/authentication.md) covers real tokens.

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
  A1[Agent with files] --> M[mindmount mount<br/>Linux FUSE, macOS NFS]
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
| Used as a folder | Mount on Linux and macOS | Yes | Through third-party tools | A checkout | Mount on Linux and macOS |
| Other access | HTTP API, CLI | Local programs | S3 API | git commands | SDKs (TypeScript, Python, Rust), CLI |
| Permissions | Per folder or file, per user, group or tenant | Unix users and modes | Bucket and IAM policies | Per repository, set by the hosting service | Each agent works in its own database file |
| Record of changes | Audit log of every change | None | Access logs, depending on the provider | Commits, with their author | Tool calls and file operations, queried with SQL |
| History | Versions per folder, folder views and restores at any moment in a window | None | Versions per object | Every commit | Snapshots by copying the database file |

Unlike git, a save in mindmount lands as it happens, with no commit or merge step.

**Does it run on macOS?** The server, the CLI and the mount do. The macOS mount is a preview:
it is a local NFS server that macOS's own `mount_nfs` mounts, and it differs from Linux in a
few ways (saves after a pause, no extended attributes); see
[The mount on macOS](docs/guide/macos.md). The playground still mounts inside a Linux
container.

## Status and limitations

- **Pre-release.** Interfaces may change.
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

## Licence

mindmount is licensed under the [Apache License 2.0](LICENSE). The vendored NFS server in
`crates/mindmount-nfs` keeps its [BSD 3-Clause licence](crates/mindmount-nfs/LICENSE); see
[NOTICE](NOTICE).
