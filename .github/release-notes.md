mindmount is a shared drive for AI agents: one server over Postgres and an S3-compatible store,
with an HTTP API, a CLI, and a mount that shows the files as an ordinary folder on Linux
(FUSE) and macOS (NFS). Permissions sit on folders, every change goes into an audit log, and
folders can keep file history.

**Pre-release:** interfaces may still change.

## Install

The `mindmount` binary (the CLI and the mount), for Linux and macOS. Linux x86_64 shown; for
another machine replace the target with `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin` or
`x86_64-apple-darwin`:

```bash
curl -fLO https://github.com/mindmount-ai/mindmount/releases/download/v${VERSION}/mindmount-x86_64-unknown-linux-gnu.tar.gz
curl -fLO https://github.com/mindmount-ai/mindmount/releases/download/v${VERSION}/SHA256SUMS
sha256sum -c SHA256SUMS --ignore-missing     # on macOS: shasum -a 256 -c SHA256SUMS --ignore-missing
tar -xzf mindmount-x86_64-unknown-linux-gnu.tar.gz
sudo install mindmount-x86_64-unknown-linux-gnu/mindmount /usr/local/bin/
mindmount --version
```

The images, for amd64 and arm64. The server ships as an image only:

```bash
docker pull ghcr.io/mindmount-ai/mindmount-server:${VERSION}   # the server
docker pull ghcr.io/mindmount-ai/mindmount:${VERSION}          # the CLI and the mount
```

The Helm chart, at the same version:

```bash
helm install mindmount oci://ghcr.io/mindmount-ai/charts/mindmount --version ${VERSION}
```

A local stack (Postgres, S3, the server) in one command, from a checkout of this tag:

```bash
MINDMOUNT_VERSION=${VERSION} docker compose up -d
```

## Requirements

- **Linux:** glibc 2.35 or later (Ubuntu 22.04+, Debian 12+), the `ca-certificates` package,
  and `fuse3` for the mount.
- **macOS:** the binary is not signed or notarized. Download it with `curl`; a browser
  download is blocked by Gatekeeper (`xattr -d com.apple.quarantine ./mindmount` clears it).
  The mount needs nothing installed.

## Known limits

- The macOS mount is a preview. A save there happens after a 1 s pause rather than at
  `close`, so a writer that loses a race with another writer gets no error; the refused save
  shows only in `/.mindmount/errors` and the log.
- The mount is not a local disk: no executable bits, no hard links, and some cache and
  editor-swap names are refused. See the
  [mount limitations](https://github.com/mindmount-ai/mindmount/blob/v${VERSION}/docs/guide/mount.md#limitations).

## Docs

- [README](https://github.com/mindmount-ai/mindmount/blob/v${VERSION}/README.md)
- [All docs](https://github.com/mindmount-ai/mindmount/blob/v${VERSION}/docs/guide/README.md)
- [The mount on macOS](https://github.com/mindmount-ai/mindmount/blob/v${VERSION}/docs/guide/macos.md)
- [Configuration and production setup](https://github.com/mindmount-ai/mindmount/blob/v${VERSION}/docs/guide/production.md)
