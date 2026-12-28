# Authentication

How the server decides who a caller is: JWTs from issuers you trust, or open mode for local use. Back to the [docs index](README.md).

`auth.mode` (or `MINDMOUNT_AUTH__MODE`) selects one of two modes:

- **`jwt`** (the default). mindmount stores no users. It trusts JWTs from the issuers you
  configure:

  ```toml
  [[auth.issuers]]
  issuer = "https://app.example.com"
  audience = "mindmount"
  jwks_url = "https://app.example.com/.well-known/jwks.json"   # or public_key_file = "issuer.pub"
  ```

  Tokens carry `tenant`, `sub`, optional `groups`, `scope` (`fs:read fs:write fs:history fs:versions fs:admin`),
  and optional `paths` (prefixes the token is limited to). Allowed algorithms: EdDSA, ES256,
  RS256. A key file (`public_key_file`) holds an Ed25519 or RSA key; an ES256 key comes from a JWKS only, and must be on P-256: another curve is skipped. The `Authorization` scheme is matched case-insensitively (`Bearer`, `bearer`), and a 401
  carries `WWW-Authenticate: Bearer`. A token longer than 16 KB (16,384 bytes) is refused with the
  same `401` as an invalid one. A token naming an unknown key id triggers a JWKS refetch, at most once every 30 s
  per issuer.

  HS256 (a shared secret) is off by default. To accept it from one issuer, set
  `auth.allow_hs256 = true` and name the environment variable holding the secret, which
  must be at least 32 bytes; the secret itself never goes in the config file:

  ```toml
  [auth]
  allow_hs256 = true

  [[auth.issuers]]
  issuer = "https://app.example.com"
  audience = "mindmount"
  hs256_secret_env = "MINDMOUNT_ISSUER_SECRET"
  ```

- **`none`** (open mode, development only). The only input is the `x-mindmount-tenant` header
  (default `default`). Every request runs as root.

The repo's `docker-compose.yaml` runs the server in open mode for local use: every request
runs as root in the `default` tenant. It also connects to Postgres as the table
owner, so the server logs that row-level security is bypassed; production does not (see
[Production setup](production.md#production-setup)).

## Who did what

Every change in the audit log names two things: the **principal**, the token's `sub` (whose
permissions applied), and the **actor**, who did the work. With no delegation the actor is the
principal. A token can name an actor with a signed `act` claim, in the RFC 8693 shape:

```json
{"tenant": "demo", "sub": "alice", "scope": "fs:read fs:write", "act": {"sub": "claude-code"}}
```

History then shows `alice via claude-code`, and `alice` when the two names are the same.

- The server reads only `act.sub`. Other keys inside `act`, and a nested `act`, are ignored and
  not stored. `act: null` is the same as no `act`. An `act` never grants or limits anything.
- A name (`sub` or `act.sub`) must be 1 to 512 bytes, with no control characters and no
  whitespace at either end. A validly signed token that breaks the rule gets `401` with
  `token has an invalid sub claim: must be 1 to 512 bytes, with no control characters and no
  whitespace at either end`, or `token has an invalid act claim: ` followed by that rule or by
  `act must be an object with a string sub`. The message never holds the value.
- The promise: **The log says whom the token was made for, not which program used it.** The
  server sees a token, never the calling program. Give each agent its own credential (its own
  mount, token file or sandbox) so the name means "this agent". Two agents that share a token
  look the same.
- There is no label a client can send: it would sit in the log like evidence and prove nothing.
  Only the token issuer signs the actor.

Two ways an issuer uses it:

- **Platform:** `sub` is the agent, `groups` is its role, and `act` may name the run or the
  responsible service.
- **Organisation:** `sub` is the employee, with narrower `paths`, and `act` is the agent.

## Development tokens

`mindmount.example.toml` trusts the development issuer `mindmount-dev` with the key in
`./dev-keys`, which is what `mindmount-server token mint` signs for by default (issuer
`mindmount-dev`, audience `mindmount`; override with `--issuer` and `--audience`). From
the repo root:

```bash
docker compose up -d postgres s3
mindmount-server migrate --database-url postgres://postgres:postgres@localhost:5433/mindmount
docker compose exec postgres psql -U postgres -d mindmount \
  -c "CREATE ROLE mindmount_server LOGIN PASSWORD 'change-me' IN ROLE mindmount_app"
mindmount-server keys generate --out ./dev-keys   # refuses to replace an existing pair without --force;
                                                  # issuer.key is readable by its owner only
AWS_ACCESS_KEY_ID=mindmountdev AWS_SECRET_ACCESS_KEY=mindmountdevsecret mindmount-server serve --config mindmount.example.toml &

export MINDMOUNT_TOKEN=$(mindmount-server token mint --key ./dev-keys/issuer.key \
  --tenant demo --sub alice --scope "fs:read fs:write fs:admin")
curl -H "Authorization: Bearer $MINDMOUNT_TOKEN" -T Cargo.toml localhost:7070/v1/files/docs/cargo.toml
mindmount ls /docs                      # the CLI reads MINDMOUNT_TOKEN

# a second token for the same user, made for an agent: the actor is claude-code
mindmount-server token mint --key ./dev-keys/issuer.key --tenant demo --sub alice \
  --scope "fs:read fs:write" --act claude-code
```

A new tenant's root grants `tenant:*` read and write, so every token of the tenant with
`fs:read` and `fs:write` can use it. To restrict a folder, set its ACL (`mindmount acl set`,
or `PUT /v1/acl`).

Moving or deleting a file or folder that has its own ACL, or a folder that holds one, needs write
access on the folder above it too. If Alice can write in `/projects/a` but not in `/projects`, she can
change every file in `a`, but she cannot move or delete `a`. If she can write only the file
`/ro/plan.md` in a folder she reads, she can edit it, but not delete it or move it away. Admins are not
limited.

A restore brings a deleted file back with the access it had: see
[File history](file-history.md). A private folder that you delete and then make again by hand is a new
folder, with the ACL of the folder above it.

Deleting a folder (`mindmount rm -r`, or `POST /v1/delete-folder`) deletes its ACL too. If only
Alice can read `/team/private`, and it is deleted and made again, the new `/team/private` has the
ACL of `/team`, so everyone who reads `/team` can read what is put there. To clear a private folder
and keep it private, delete the files in it instead: the empty folder keeps its ACL. A mount does
this: `rm -r` there deletes the files, and a folder with its own ACL stays, empty, with that ACL.

A file's own ACL survives a save by rename. If only Alice can read `/wide/secret.md` in a folder
everyone reads, and her editor writes a temp file and renames it over `secret.md`, still only
Alice can read it.

`mv` over an existing file works like `cp` followed by `rm`: the file keeps its own permissions, and
an ACL on the renamed file is dropped. If only Alice can read `/share/draft.md` and she renames it
over `/team/report.md`, everyone who reads `/team` can read the new content. Moved to a name that is
free, a file keeps its own ACL.

Until the rename, the temp file has the folder's ACL, so everyone who reads `/wide` can read the
new content for that time, or for longer if the editor stops before the rename. Keep secret files
in a folder with its own ACL.

A top-level folder is protected from being moved or deleted only when the root is closed, because
the default root lets everyone write. Before you rely on the ACL of a folder such as `/team`, close the root:

```bash
mindmount acl set /      # no entries: admins only
```

After that, only admins can create top-level entries, and anything without an ACL of its own or
above it is for admins only. A folder on the way to something a caller can read stays visible.

`mindmount` comes from the [release](../../README.md#install). The server
ships as an image only, so where `mindmount-server` is not installed, run
`cargo run -p mindmount-server --` from the checkout.
