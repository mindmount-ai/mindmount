# mindmount docs

Start with the [README](../../README.md) for what mindmount is and a first run.

**Learn**

- [Two agents, one folder](tutorial-two-agents.md): a guided first run with two agents, a kept folder and the change log.
- [Concepts](concepts.md): folders, anchors, ACLs, links, file history, the change feed, the audit log.

**Use**

- [The mount](mount.md): `mindmount mount`, how it behaves, the status folder, [settings](mount.md#mount-settings) and [limitations](mount.md#limitations).
- [The mount on macOS](macos.md): the NFS backend, what differs from Linux, `.DS_Store` and npm.
- [CLI](cli.md): every `mindmount` command, `--json` and exit status.
- [File history](file-history.md): turn history on for a folder; read, compare and restore it as it was.
- [Authentication](authentication.md): JWT issuers, scopes, open mode and development tokens.
- [HTTP API](api.md): the `/v1` routes, conditional and retried requests, chunks, copies and errors.

**Run**

- [Configuration and production setup](production.md): config keys, database roles, object storage, background jobs, several instances.
- [The Helm chart](../../charts/mindmount/README.md): the server on Kubernetes.
- [Running the mount as a sidecar](deploy/sidecar.md) and [on Kubernetes](deploy/kubernetes.md).
- [Performance](performance.md): the server and mount benchmarks.

**Reference**

- [Glossary](../glossary.md): the terms these pages use.
- [Contributing](../../CONTRIBUTING.md): building and testing the code.
- Designs are in [specs/](../specs/), implementation plans in [plans/](../plans/).
