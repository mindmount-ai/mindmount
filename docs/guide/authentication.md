# Authentication

How the server decides who a caller is: JWTs from issuers you trust, or open mode for local use. Back to the [docs index](README.md).

`auth.mode` (or `MINDMOUNT_AUTH_MODE`) selects one of two modes:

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
  RS256. ES256 keys must be on P-256: another curve fails at startup (a key file) or is skipped (a JWKS). The `Authorization` scheme is matched case-insensitively (`Bearer`, `bearer`), and a 401
  carries `WWW-Authenticate: Bearer`. A token naming an unknown key id triggers a JWKS refetch, at most once every 30 s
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

- **`none`** (open mode, development only). The caller is taken from headers:
  `x-mindmount-tenant` (default `default`), `x-mindmount-principal`, `x-mindmount-groups`
  (comma-separated) and `x-mindmount-scope`. Without a principal the request runs as root.

The repo's `docker-compose.yaml` runs the server in open mode for local use: requests without
identity headers run as root in the `default` tenant. It also connects to Postgres as the table
owner, so the server logs that row-level security is bypassed; production does not (see
[Production setup](production.md#production-setup)).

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
```

A new tenant's root grants `tenant:*` read and write, so every token of the tenant with
`fs:read` and `fs:write` can use it. To restrict a folder, set its ACL (`mindmount acl set`,
or `PUT /v1/acl`). Run `cargo run -p mindmount-server --` where `mindmount-server` is not installed, and
`cargo run -p mindmount-cli --` where `mindmount` is not installed.
