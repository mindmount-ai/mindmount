# Two agents, one folder

Two agents share one mindmount tenant. Each mounts it as a folder with its own token, a folder
is kept for one of them, and the change log shows who wrote what. Back to the
[docs index](README.md).

Two ways to run it:

- **In containers** (any host with Docker, macOS included): the [playground](../../docker/playground/README.md)
  runs the server, Postgres, S3 and a Linux box that mounts. Nothing is mounted on your machine.
- **On a Linux host**: build the binaries and mount in your own shell.

## In containers

Start the stack from the repo root. The first start builds the images:

```bash
docker compose -f docker/playground/docker-compose.yaml up -d --build --wait
```

Mint three tokens in the `demo` tenant: an admin, and two agents with a role each (`--groups`):

```bash
pg() { docker compose -f docker/playground/docker-compose.yaml "$@"; }
pg run --rm token admin "fs:read fs:write fs:admin"
pg run --rm token research-agent "fs:read fs:write" --groups research
pg run --rm token finance-agent  "fs:read fs:write" --groups finance
pg exec box bash
```

In the box, mount the tenant once per agent. `mount.sh <user>` mounts at `/mnt/<user>` with
that user's token, and `as.sh <user>` runs the `mindmount` CLI as that user:

```bash
mount.sh admin
mount.sh research-agent
mount.sh finance-agent

mkdir -p /mnt/admin/finance /mnt/admin/research
echo "Q3 numbers" > /mnt/admin/finance/q3.md
echo "Interview notes" > /mnt/admin/research/notes.md
sync /mnt/admin/finance/q3.md /mnt/admin/research/notes.md   # send the saves now

as.sh admin acl set /finance group:finance=rw     # only the finance group from now on
as.sh admin acl get /finance
```

Each agent sees its own view of the same files:

```bash
ls /mnt/research-agent          # research/ only: finance/ is not listed
ls /mnt/finance-agent           # finance/ and research/
cat /mnt/finance-agent/finance/q3.md
grep -r "Interview" /mnt/research-agent
```

An access change reaches the mounts within about a second. Now let the finance agent write,
and ask who changed what (the admin token can read the change log):

```bash
echo "Q3 numbers, revised" > /mnt/finance-agent/finance/q3.md
sync /mnt/finance-agent/finance/q3.md
as.sh admin history -r /        # time, who, operation, path
```

The principal of each change is the `sub` of the token that made it: `admin`, then
`finance-agent`; a token minted with `--act` adds the actor, shown as `<sub> via <agent>`. Use
one token per agent so the log tells them apart.

To keep old versions of a folder too, turn its history on, and read or restore it as it was
at any moment ([File history](file-history.md)):

```bash
as.sh admin anchor set /finance --history on
```

Stop a mount with `unmount.sh <user>`; it saves pending writes first. Stop the stack from the
host with `docker compose -f docker/playground/docker-compose.yaml down -v`. The playground
[README](../../docker/playground/README.md) has more: open mode, tokens limited to some paths,
and watching the tables from `psql`.

## On a Linux host

You need Linux with FUSE (`/dev/fuse` and `fusermount3`, from the `fuse3` package), Docker
with Compose, and a Rust toolchain. The mount opens the folder to other users
(`allow_other`), so run it as root or set `user_allow_other` in `/etc/fuse.conf`. Never mount
on a macOS or Windows host; use the containers above.

Build both binaries and start Postgres and S3. The server connects as its own role, so
row-level security applies, as in production ([Production setup](production.md#production-setup)):

```bash
cargo build --release -p mindmount-server && cargo build --release -p mindmount-cli
export PATH="$PWD/target/release:$PATH"

docker compose up -d postgres s3
mindmount-server migrate --database-url postgres://postgres:postgres@localhost:5433/mindmount
docker compose exec postgres psql -U postgres -d mindmount \
  -c "CREATE ROLE mindmount_server LOGIN PASSWORD 'change-me' IN ROLE mindmount_app"
mindmount-server keys generate --out ./dev-keys
AWS_ACCESS_KEY_ID=mindmountdev AWS_SECRET_ACCESS_KEY=mindmountdevsecret \
  mindmount-server serve --config mindmount.example.toml &
```

`mindmount.example.toml` trusts the development issuer, whose key `keys generate` just wrote
(see [Authentication](authentication.md#development-tokens)). Mint the tokens. They expire
after an hour; `--ttl` sets another lifetime in seconds:

```bash
mint() { mindmount-server token mint --key ./dev-keys/issuer.key --tenant demo "$@"; }
export MINDMOUNT_TOKEN=$(mint --sub admin --scope "fs:read fs:write fs:admin")
mint --sub research-agent --groups research > research.jwt
mint --sub finance-agent  --groups finance  > finance.jwt
```

The CLI reads `MINDMOUNT_TOKEN`, so these commands run as the admin:

```bash
echo "Q3 numbers" | mindmount put - /finance/q3.md
echo "Interview notes" | mindmount put - /research/notes.md
mindmount acl set /finance group:finance=rw
```

Mount as the research agent. The mount runs in the foreground, so use a second terminal (and a
third for the finance agent, with `finance.jwt`):

```bash
mindmount mount ~/kb-research --token-file research.jwt --cache-dir ~/.mindmount-cache
```

```bash
ls ~/kb-research                # research/, not finance/
grep -r "Interview" ~/kb-research
mindmount history -r /          # who changed what
```

Stop the mount with `Ctrl-C` in its terminal, or `fusermount3 -u ~/kb-research`. Every flag
and behaviour of the mount is in [The mount](mount.md).
