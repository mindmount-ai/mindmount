# mindmount playground

The mindmount server with its own Postgres and S3, and a box running the production mount image
(`Dockerfile`, target `mount`) to mount and play in. Nothing is mounted on your machine. Run
everything from the repo root.

| File | Mounted at | What it does |
|---|---|---|
| `docker-compose.yaml` | | The stack. `PLAYGROUND_AUTH=none` on `up` switches the server to open mode. |
| `server.toml` | `mindmount:/etc/mindmount/server.toml` | Trusts JWTs signed with the playground key. |
| `scripts/mint-token.sh` | `token:/playground/scripts` | Mints a user's token; runs from the host (below). |
| `scripts/*.sh` | `box:/playground/scripts` (on `PATH`) | Mounts, and the CLI as a given user. |
| `queries.sql` | `postgres:/playground/queries.sql` | Named queries for watching the tables. |

`.data` on the host (git-ignored) holds the issuer key pair in `keys`, generated once by the `keys`
service, and the minted tokens in `tokens`. The server reads the public key; only the `token`
service reads the private key, so the box never holds it. The box reads `.data/tokens`.
Metrics are at `http://mindmount:9464/metrics` inside the compose network; no port is published.

## Start

The first start builds the images, and the builds download crates and Debian packages. Later
starts reuse the images and need no internet:

```bash
docker compose -f docker/playground/docker-compose.yaml up -d --build --wait   # first time, and after a code change
docker compose -f docker/playground/docker-compose.yaml up -d --wait           # later starts, offline
docker compose -f docker/playground/docker-compose.yaml exec box bash          # terminal 1
docker compose -f docker/playground/docker-compose.yaml exec postgres psql -U postgres -d mindmount   # terminal 2
```

## From the host

Mint a token for each user, after `up` has started the stack (it creates the keys). The one-shot `token` service writes it to `.data/tokens/<user>.jwt`,
which the box sees as `/root/tokens/<user>.jwt`. The tenant is `demo`; set another with
`-e PLAYGROUND_TENANT=<tenant>` after `run --rm`:

```bash
docker compose -f docker/playground/docker-compose.yaml run --rm token admin "fs:read fs:write fs:admin"
docker compose -f docker/playground/docker-compose.yaml run --rm token bob     # fs:read fs:write
```

`PLAYGROUND_TOKEN_NAME` names the token file (default: the user), so one user can have several
tokens. `--act <agent>` adds the signed `act` claim, the token's actor. A playground made before
the actor existed needs `docker compose -f docker/playground/docker-compose.yaml down -v` once:
the schema changed in place, and the old database refuses to migrate.

## Who did what

Alice has two tokens, one plain and one made for Claude Code. Mount each, write a file through
each, and read the log ([Authentication](../../docs/guide/authentication.md#who-did-what)):

```bash
docker compose -f docker/playground/docker-compose.yaml run --rm token alice
docker compose -f docker/playground/docker-compose.yaml run --rm -e PLAYGROUND_TOKEN_NAME=claude token alice "fs:read fs:write" --act claude-code
docker compose -f docker/playground/docker-compose.yaml exec box mount.sh alice
docker compose -f docker/playground/docker-compose.yaml exec box mount.sh claude
docker compose -f docker/playground/docker-compose.yaml exec box as.sh admin history -r / --actor claude-code
```

Both tokens have Alice's permissions. Write `/mnt/alice/a.md` and `/mnt/claude/b.md` first; the
last command lists only what `claude-code` did. Without `--actor`, `as.sh admin history -r /`
shows `alice` and `alice via claude-code` (mint the `admin` token first, as above).

## In the box (terminal 1)

The box already has `fuse3`, the CA certificates, and `mindmount` (the mount and the CLI).

```bash
mount.sh admin                                     # /mnt/admin, logs to /var/log/mindmount-admin.log
mount.sh bob                                       # /mnt/bob

mkdir -p /mnt/admin/secret && echo "admin only" > /mnt/admin/secret/plan.txt
as.sh admin acl set /secret                 # no entries: admin-only; bob no longer sees /secret
as.sh admin acl set /secret user:bob=r      # bob reads it (after the 1 s cache); writes are refused
as.sh admin acl get /secret                 # the carrier and its entries
as.sh admin acl clear /secret               # /secret inherits the root's ACL again

unmount.sh bob               # SIGTERM: saves pending writes, then detaches
```

- `as.sh <user> <command>` runs the `mindmount` CLI with that user's token. The CLI works
  without a mount too: `as.sh bob ls /`, `as.sh bob cat /secret/plan.txt`,
  `as.sh bob --json stat /secret`. `mindmount --help` lists every command.
- A new tenant's root lets every user of the tenant read and write (`tenant:*`).
  `acl set <path>` with no entries takes a folder away from them; with entries
  (`user:<id>=r|rw`, `group:<id>=r|rw`, `tenant:*=r|rw`) it replaces the path's entries.
- A token limited with `--paths` cannot read the tenant root, so mount its subtree:
  from the host `docker compose -f docker/playground/docker-compose.yaml run --rm token bob "fs:read fs:write" --paths /notes`, then in the box
  `mount.sh bob --root /notes`.
- Re-minting a token (the same `run --rm token` command) takes effect without remounting.
- Saves happen on `close`, and `bash` ignores close errors: a refused save shows in
  `/mnt/<user>/.mindmount/errors` and the mount's log, not on the command line.

## In psql (terminal 2)

```
\i /playground/queries.sql
:nodes          -- also :tenants :changes :deletes :acl
\watch 1        -- re-run the last query every second
```

## Troubleshooting

First look, from the repo root:

```bash
docker compose -f docker/playground/docker-compose.yaml ps -a            # migrate and keys exit 0; the rest run
docker compose -f docker/playground/docker-compose.yaml logs migrate | tail        # ends with "migrations applied"
docker compose -f docker/playground/docker-compose.yaml logs mindmount | tail -30   # server errors, 401 reasons
docker compose -f docker/playground/docker-compose.yaml exec box cat /mnt/<user>/.mindmount/status   # reachable, last_success, token_expires
docker compose -f docker/playground/docker-compose.yaml exec box cat /mnt/<user>/.mindmount/errors   # refused saves
docker compose -f docker/playground/docker-compose.yaml exec box tail -50 /var/log/mindmount-<user>.log
```

| Symptom | Cause | Fix |
|---|---|---|
| `up` without `--build` tries to build or download | The images were never built, or were removed | Run `up -d --build --wait` once while online |
| No tables in psql | Only `postgres` was started, so `migrate` never ran (`logs migrate` is empty) | `up -d --wait` (starts everything; migrate runs before the server) |
| `psql localhost:5555` refused | The playground is not running, or the port is taken | `ps -a`; `lsof -nP -iTCP:5555 -sTCP:LISTEN`. Ports are `HOST:CONTAINER` (`127.0.0.1:5555:5432`); a port change needs `up -d` to recreate the container |
| psql connects but shows a different database | You reached the main stack (`docker-compose.yaml`, port 5433) | The playground is 5555, the main stack 5433 |
| `\i /playground/queries.sql` not found | That path exists only inside the container | From the Mac: `\i docker/playground/queries.sql` |
| The server is unreachable from the Mac | The playground server publishes no port | Use `mindmount` in the box (`$MINDMOUNT_SERVER` is set), or add `ports: ["127.0.0.1:7071:7070"]` |
| Mount fails: `/dev/fuse` or "permission denied" at mount | The container lost its FUSE settings | `up -d --force-recreate box` |
| Every request 401 | Token expired (1 h), or the key changed after the token was minted (`.data/keys` deleted) | `run --rm token <user> …` again from the host (the mount picks it up); after a key change also `restart mindmount` |
| `forbidden` from `acl` | The admin token was minted without `fs:admin` | From the host, `run --rm token admin "fs:read fs:write fs:admin"` |
| Bob reads everything | A new tenant's root grants `tenant:*` read and write | `as.sh admin acl set <path>`, then add entries |
| EACCES everywhere with a `--paths` token | The token cannot read the tenant root | `mount.sh <user> --root <path>` |
| A write "worked" but is not in `nodes` | The save happens on close and was refused (403, conflict) | `.mindmount/errors` and the mount log; bash does not show close errors |
| `Transport endpoint is not connected` | The mount process died, leaving a dead mount | `umount -l /mnt/<user>`, then `mount.sh <user>` |
| `unmount.sh` hangs | Something in the box still uses the folder (a shell `cd`'d into it) | Leave the folder; or `umount -l /mnt/<user>` |
| Code change not reflected | The images are from the last build | `up -d --build --wait`, then remount |
| Container names clash with the main stack | Both stacks run | They are separate projects (`mindmount` and `mindmount-playground`); only ports can clash |

The commands in the table's Fix column are `docker compose -f docker/playground/docker-compose.yaml <command>`
when they are compose commands, and run in the box otherwise.

Start over:

```bash
docker compose -f docker/playground/docker-compose.yaml down -v
rm -r docker/playground/.data
docker compose -f docker/playground/docker-compose.yaml up -d --wait
```

## Stop

```bash
docker compose -f docker/playground/docker-compose.yaml down -v    # deletes the database and S3 data
rm -r docker/playground/.data                               # optional: a new key on the next start
```
