# agent-fs playground

The agent-fs server with its own Postgres and S3, and a plain Ubuntu 24.04 box to install
the mount into. Nothing is mounted on your machine. Run everything from the repo root.

| File | Mounted at | What it does |
|---|---|---|
| `docker-compose.yaml` | | The stack. `PLAYGROUND_AUTH=none` on `up` switches the server to open mode. |
| `server.toml` | `agent-fs:/etc/agent-fs/server.toml` | Trusts JWTs signed with the playground key. |
| `scripts/*.sh` | `ubuntu:/playground/scripts` (on `PATH`) | Install, tokens, mounts and permissions. |
| `queries.sql` | `postgres:/playground/queries.sql` | Named queries for watching the tables. |

Two host folders under `.data/` (git-ignored) are shared with the containers:

- `.data/keys`: the issuer key pair, generated once by the `keys` service. The server reads
  the public key; the Ubuntu box reads the private key so it can mint tokens.
- `.data/bin`: the mount binary, copied there by `mount-binary` and installed from
  `/opt/agent-fs` in the Ubuntu box.

## Start

```bash
docker compose -f docker/playground/docker-compose.yaml up -d --build --wait
docker compose -f docker/playground/docker-compose.yaml exec ubuntu bash               # terminal 1
docker compose -f docker/playground/docker-compose.yaml exec postgres psql -U postgres -d agent_fs   # terminal 2
```

## In Ubuntu (terminal 1)

```bash
install-mount.sh                                   # fuse3, ca-certificates, curl, the binary
mint-token.sh admin "fs:read fs:write fs:admin"    # /root/tokens/admin.jwt, tenant "demo"
mint-token.sh bob                                  # fs:read fs:write
mount.sh admin                                     # /mnt/admin, logs to /var/log/agent-fs-admin.log
mount.sh bob                                       # /mnt/bob

mkdir -p /mnt/admin/secret && echo "admin only" > /mnt/admin/secret/plan.txt
lock.sh /secret              # no ACL entries: admin-only; bob no longer sees /secret
grant.sh /secret bob read    # bob reads it (after the 1 s cache); writes are refused

unmount.sh bob               # SIGTERM: saves pending writes, then detaches
```

- A new tenant's root lets every user of the tenant read and write (`tenant:*`). `lock.sh`
  takes a folder away from them; `grant.sh` replaces a path's entries with one user's.
- A token limited with `--paths` cannot read the tenant root, so mount its subtree:
  `mint-token.sh bob "fs:read fs:write" --paths /notes` then `mount.sh bob --root /notes`.
- Re-minting a token into the same file takes effect without remounting.
- Saves happen on `close`, and `bash` ignores close errors: a refused save shows in
  `/mnt/<user>/.agent-fs/errors` and the mount's log, not on the command line.

## In psql (terminal 2)

```
\i /playground/queries.sql
:nodes          -- also :tenants :changes :blobs :acl
\watch 1        -- re-run the last query every second
```

## Troubleshooting

Run from the repo root, with a shorthand for the compose command:

```bash
alias pg='docker compose -f docker/playground/docker-compose.yaml'
```

First look:

```bash
pg ps -a                                   # every service: migrate, keys, mount-binary exit 0; the rest run
pg logs migrate | tail                     # ends with "migrations applied"
pg logs agent-fs | tail -30                # server errors, 401 reasons
pg exec ubuntu cat /mnt/<user>/.agent-fs/status    # reachable, last_success, token_expires
pg exec ubuntu cat /mnt/<user>/.agent-fs/errors    # refused saves
pg exec ubuntu tail -50 /var/log/agent-fs-<user>.log
```

| Symptom | Cause | Fix |
|---|---|---|
| No tables in psql | Only `postgres` was started, so `migrate` never ran (`pg logs migrate` is empty) | `pg up -d --build --wait` (starts everything; migrate runs before the server) |
| `psql localhost:5555` refused | The playground is not running, or the port is taken | `pg ps -a`; `lsof -nP -iTCP:5555 -sTCP:LISTEN`. Ports are `HOST:CONTAINER` (`127.0.0.1:5555:5432`); a port change needs `pg up -d` to recreate the container |
| psql connects but shows a different database | You reached the main stack (`docker-compose.yaml`, port 5433) | The playground is 5555, the main stack 5433; Ventos's own Postgres is 5432 |
| `\i /playground/queries.sql` not found | That path exists only inside the container | From the Mac: `\i docker/playground/queries.sql` |
| `curl agent-fs:7070` fails from the Mac | The playground server publishes no port | Call it from the Ubuntu box (`$AGENT_FS_SERVER`), or add `ports: ["127.0.0.1:7071:7070"]` |
| Mount panics: "No CA certificates were loaded" | `ca-certificates` missing in the Ubuntu box | `install-mount.sh` (installs it); a known product issue |
| Mount fails: `/dev/fuse` or "permission denied" at mount | The container lost its FUSE settings | `pg up -d --force-recreate ubuntu`, then `install-mount.sh` again (a recreated box is a fresh Ubuntu) |
| Every request 401 | Token expired (1 h), or the key changed after the token was minted (`.data/keys` deleted) | `mint-token.sh <user> …` again (the mount picks it up); after a key change also `pg restart agent-fs` |
| `fs:admin` required / `grant.sh` 403 | The admin token was minted without `fs:admin` | `mint-token.sh admin "fs:read fs:write fs:admin"` |
| Bob reads everything | A new tenant's root grants `tenant:*` read and write | `lock.sh <path>`, then `grant.sh` |
| EACCES everywhere with a `--paths` token | The token cannot read the tenant root | `mount.sh <user> --root <path>` |
| A write "worked" but is not in `nodes` | The save happens on close and was refused (403, conflict) | `.agent-fs/errors` and the mount log; bash does not show close errors |
| `Transport endpoint is not connected` | The mount process died, leaving a dead mount | `umount -l /mnt/<user>`, then `mount.sh <user>` |
| `unmount.sh` hangs | Something in the box still uses the folder (a shell `cd`'d into it) | Leave the folder; or `umount -l /mnt/<user>` |
| Code change not reflected | Images and the copied binary are from the last build | `pg up -d --build --wait`; for the mount also `install-mount.sh` and remount |
| Container names clash with the main stack | Both stacks run | They are separate projects (`agent-fs` and `agent-fs-playground`); only ports can clash |

Start over:

```bash
pg down -v && rm -r docker/playground/.data && pg up -d --build --wait
```

## Stop

```bash
docker compose -f docker/playground/docker-compose.yaml down -v    # deletes the database and S3 data
rm -r docker/playground/.data                               # optional: a new key on the next start
```
