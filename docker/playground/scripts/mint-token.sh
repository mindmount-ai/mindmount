#!/usr/bin/env bash
# Usage, from the repo root:
#   docker compose -f docker/playground/docker-compose.yaml run --rm [-e PLAYGROUND_TENANT=t] token \
#     <user> [scope] [extra `mindmount-server token mint` flags...]
# Runs in the `token` service. Writes /tokens/<name>.jwt (docker/playground/.data/tokens on the host,
# /root/tokens in the box), where <name> is $PLAYGROUND_TOKEN_NAME, default <user>. Scope defaults to
# "fs:read fs:write"; give "fs:read fs:write fs:admin" for an admin. Extra flags: --groups, --paths,
# --ttl, --act <agent> (the token's actor: history shows "<user> via <agent>"). A second token for
# the same user needs its own name, so it does not replace the first:
#   run --rm -e PLAYGROUND_TOKEN_NAME=claude token alice "fs:read fs:write" --act claude-code
set -euo pipefail

if ! command -v mindmount-server >/dev/null; then
  echo "mint-token.sh runs only in the token service. Mint tokens from the host with:" >&2
  echo "  docker compose -f docker/playground/docker-compose.yaml run --rm token <user> [scope]" >&2
  exit 1
fi

user="${1:?usage: mint-token.sh <user> [scope] [extra flags...]}"
scope="${2:-fs:read fs:write}"
shift $(( $# >= 2 ? 2 : 1 ))

mkdir -p /tokens
token_file="/tokens/${PLAYGROUND_TOKEN_NAME:-$user}.jwt"
# Re-minting into the same file is safe: a mount re-reads its token file when it changes.
mindmount-server token mint --key /keys/issuer.key --tenant "${PLAYGROUND_TENANT:-demo}" \
  --sub "$user" --scope "$scope" "$@" > "$token_file.tmp"
mv "$token_file.tmp" "$token_file"
echo "docker/playground/.data/tokens/${PLAYGROUND_TOKEN_NAME:-$user}.jwt"
