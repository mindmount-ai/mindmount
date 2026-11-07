# Ventos integration (idea)

Status: a high-level idea, not built. It describes how a Ventos sandbox gets a mounted agent-fs
folder and how the mount proves whose files it may touch. Nothing here changes agent-fs's core
model: the server stays a plain JWT verifier and knows nothing about Kubernetes or Ventos.

## The pieces

| Piece | Role |
|---|---|
| Ventos backend | Creates sandbox pods, knows which user and org each sandbox belongs to, and issues agent-fs JWTs. |
| agent-fs server | Stores files, enforces ACLs. Trusts JWTs signed by the backend (fetched from the backend's JWKS). |
| Sandbox pod: `sandbox` container | Runs the agent's code. Sees files under `/workspace/fs`. Holds no token and no privileges. |
| Sandbox pod: `agent-fs-mount` sidecar | Runs `agent-fs mount`. Holds the pod's Kubernetes identity token and the agent-fs JWT. |
| Kubernetes | Issues and rotates a projected ServiceAccount token for the sidecar, and verifies it (TokenReview). |

## Identity flow

Kubernetes tells the backend *which pod* is calling; the backend turns that into *which user
and org*, and hands the sidecar an agent-fs JWT that says so.

```mermaid
sequenceDiagram
    participant K as kubelet
    participant S as agent-fs-mount sidecar
    participant B as Ventos backend
    participant API as Kubernetes API
    participant F as agent-fs server

    K->>S: projected SA token (aud: ventos-sandbox-identity), rotated by the kubelet
    S->>B: POST /sandbox/agent-fs-token  (Bearer: SA token)
    B->>API: TokenReview (audience ventos-sandbox-identity)
    API-->>B: authenticated, pod name + uid
    B->>B: look up the sandbox by pod uid → user_id, org_id
    B-->>S: agent-fs JWT (tenant=org_id, sub=user_id, scope, paths), expires in ~30 min
    S->>F: file requests (Bearer: agent-fs JWT)
    F->>B: GET /.well-known/jwks.json (at startup, every 10 min, on an unknown key id)
    Note over S: re-exchanges at ~80% of the JWT's lifetime and after a 401
```

1. **The backend creates the sandbox pod** for a (user, org) and records the pod's uid against the
   sandbox. The pod sets `automountServiceAccountToken: false` and mounts a projected
   ServiceAccount token **only into the sidecar**.
2. **The kubelet writes the identity token** into the sidecar and rotates it before it expires.
   It is signed by the cluster, bound to this pod (name and uid), and stops being valid when the
   pod is deleted. Its audience is the backend's exchange, not agent-fs: agent-fs never sees it.
3. **The sidecar exchanges it** with the backend at startup.
4. **The backend verifies it** with TokenReview, which checks the signature, the audience, the
   expiry and that the pod still exists. It then finds the sandbox by **pod uid**, not name, so a
   recreated pod with the same name cannot inherit an old identity. The backend's own sandbox
   record is the source of truth; pod labels (`ventos.ai/user-id`, `ventos.ai/org-id`) are a
   fallback that needs `get pods` permission.
5. **The backend mints a short-lived agent-fs JWT** with the claims agent-fs already understands:
   `iss` (the backend), `aud=agent-fs`, `tenant=<org_id>`, `sub=<user_id>`, `scope`, and optionally
   `groups` and `paths`. It decides scopes and paths with full product knowledge.
6. **The mount uses the JWT** for every request, and repeats the exchange before the JWT expires
   (at about 80% of its lifetime) and after a 401.

## The sandbox pod

```yaml
spec:
  serviceAccountName: sandbox
  automountServiceAccountToken: false        # the sandbox container gets no Kubernetes token
  initContainers:
    - name: agent-fs-mount                   # native sidecar (Kubernetes 1.29+)
      image: agent-fs-mount:<version>
      restartPolicy: Always
      args: ["mount", "/shared/fs", "--uid", "1000", "--gid", "1000",
             "--identity-token-file", "/var/run/ventos/identity/token",
             "--token-exchange-url", "http://backend.ventos/sandbox/agent-fs-token"]
      env: [{ name: AGENT_FS_SERVER, value: "http://agent-fs:7070" }]
      securityContext: { privileged: true }  # required by Bidirectional propagation
      volumeMounts:
        - { name: fs, mountPath: /shared, mountPropagation: Bidirectional }
        - { name: identity, mountPath: /var/run/ventos/identity, readOnly: true }
      startupProbe:
        exec: { command: ["cat", "/shared/fs/.agent-fs/status"] }
        periodSeconds: 1
        failureThreshold: 30
  containers:
    - name: sandbox
      securityContext: { runAsUser: 1000, runAsGroup: 1000 }
      volumeMounts:
        - { name: fs, mountPath: /workspace, mountPropagation: HostToContainer }
  volumes:
    - { name: fs, emptyDir: {} }
    - name: identity
      projected:
        sources:
          - serviceAccountToken:
              audience: ventos-sandbox-identity
              expirationSeconds: 3600
              path: token
```

- The sandbox container sees the files through the mount and acts with the sidecar's
  permissions. That is intended: the mount is the boundary, and the sandbox never holds a
  credential it could take elsewhere.
- The sandbox shares the pod's network, so it can reach the exchange endpoint, but without the
  identity token it gets nothing.
- The sidecar must be allowed to reach the backend and the agent-fs server through the sandbox
  network policy.

## What to build

**Ventos backend**

- `POST /sandbox/agent-fs-token`: takes the identity token as a bearer token, runs TokenReview,
  looks the sandbox up by pod uid, and returns `{ "token": "<jwt>", "expires_at": "<time>" }`.
  It returns 401 for a token that fails review and 404 for a pod with no sandbox record.
- An Ed25519 signing key kept in the secret store, and `GET /.well-known/jwks.json` publishing its
  public half. A new key is added to the JWKS before it signs anything, and the old one is removed
  only after its last token has expired.
- RBAC: `create tokenreviews` (and `get pods` if labels are used).
- Sandbox pods: the projected identity volume, `automountServiceAccountToken: false`, and the
  pod uid saved on the sandbox record.

**agent-fs mount**

- `--identity-token-file` and `--token-exchange-url`, an alternative to `--token-file`.
  The mount exchanges at startup, at about 80% of the JWT's lifetime and after a 401, keeps the
  JWT in memory, and shows its expiry in the status file as it does today.
- A failed exchange retries with exponential backoff and a cap. The current JWT keeps working
  until it expires; after that, requests are refused and the error shows in
  `/.agent-fs/errors` and the log.

**agent-fs server**

- Configuration only: one issuer pointing at the backend.

  ```toml
  [[auth.issuers]]
  issuer = "https://backend.ventos"
  audience = "agent-fs"
  jwks_url = "http://backend.ventos/.well-known/jwks.json"
  ```

## Console tools: search through the API

The agent's console tools (`grep`, `glob`) run in the backend. For paths under the mount they
should call agent-fs directly instead of running `grep -r` or `find` through the mount:

| | Through the mount (`grep -r`) | `POST /v1/grep` |
|---|---|---|
| Files searched | 5,120 | 110,000 |
| Time | 1.3–1.6 s | 170 ms (p50) |

The mount is batched already (a recursive walk reads its subtree in `read-batch` pages, about 20
requests for 5,120 files), but `grep` still makes about four kernel calls per file, and each one
is a round trip through FUSE. The server runs one query instead: a `LIKE` pre-filter on the
pattern's literals, then the regex on the candidates' lines.

**What the API already offers**

- `POST /v1/grep`: regex or literal (`fixed`), `case_insensitive`, `include_glob`, `output`
  (lines, files or counts), `context_lines`, `limit`; NDJSON results with a closing summary
  (`complete`, `files_scanned`, `skipped_blob_files`).
- `POST /v1/glob`: `pattern` under `path`, with `limit`; returns paths.
- Both enforce the caller's ACLs, like every other endpoint.

That covers what the tools' `grep_raw` and `glob_info` take and return.

**What to build**

- Backend: an `AgentFsBackend` beside `vfs_backend.py` and `sandbox_backend.py` whose `grep_raw`
  and `glob_info` call agent-fs over httpx and read the NDJSON stream. The tool routes by path:
  under the mount (`/workspace/fs/...`, translated to the agent-fs path) it calls the API;
  sandbox-local paths (`/tmp`, `/home/sandbox`) still run inside the sandbox.
- agent-fs: `size_bytes` on each glob result, since `glob_info` returns sizes.

**Limits to carry into the tools**

- Files whose content is in S3 (large files) are not searched; the summary counts them as
  `skipped_blob_files`, and the tool should say so. `grep -r` through the mount does read them.
- A file still open for writing in the sandbox is saved on close, so the API sees its previous
  version until then. A finished command has closed its files.
- There is no search index: each search scans the tenant's inline files. A search that runs out
  of time answers 503 with `Retry-After`. Much larger tenants would need a trigram index.
- The backend needs a token acting for the user (see Backend access under open questions).

## Lifetimes and revocation

| Token | Lifetime | Renewed by |
|---|---|---|
| Kubernetes identity token | 1 hour | the kubelet, at ~80% |
| agent-fs JWT | ~30 minutes | the mount, at ~80% and after a 401 |

Deleting the sandbox pod makes its identity token fail TokenReview, so no new agent-fs JWT is
issued. A JWT already issued stays valid until it expires, which is why it is short-lived.
Revoking a user without deleting the pod works the same way: the backend refuses the next
exchange.

## Local development

Without a cluster there is no identity token. The mount keeps today's `--token-file`: a JWT
minted with `agent-fs token mint` (or by the backend's dev endpoint) is bind-mounted into the
sidecar, as in [`docker/playground`](../docker/playground/README.md). The exchange can be tested
end to end in Docker with a stub exchange service that accepts any identity token and mints a
JWT with the playground key.

## Open questions

- **Scopes and paths per user.** Which folders does a user's sandbox get: the whole org tenant,
  or a user folder plus shared org folders (`paths`)? Do Ventos teams map to `groups`?
- **Default ACLs.** A new tenant's root lets every user of the tenant read and write
  (`tenant:*`). Who sets up per-user folders and their ACLs, and when?
- **Backend access.** The backend's own file tools will call agent-fs directly. They need their
  own service token (for example `fs:admin`, or a `sub` per acting user).
- **Sandbox runtimes.** gVisor and Kata may not propagate mounts between containers; verify the
  runtime the sandboxes use.
- **Privileged sidecar.** Bidirectional propagation requires `privileged`. A node-level driver
  handing the sidecar an open `/dev/fuse` descriptor would remove that; it is not built.
