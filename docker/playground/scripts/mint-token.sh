#!/usr/bin/env bash
# Usage: mint-token.sh <user> [scope] [extra `mindmount token mint` flags...]
# Writes /root/tokens/<user>.jwt. Scope defaults to "fs:read fs:write"; give
# "fs:read fs:write fs:admin" for an admin. Extra flags: --tenant, --groups, --paths, --ttl.
set -euo pipefail

user="${1:?usage: mint-token.sh <user> [scope] [extra flags...]}"
scope="${2:-fs:read fs:write}"
shift $(( $# >= 2 ? 2 : 1 ))

mkdir -p /root/tokens
token_file="/root/tokens/$user.jwt"
# Re-minting into the same file is safe: a mount re-reads its token file when it changes.
mindmount token mint --key /keys/issuer.key --tenant "${PLAYGROUND_TENANT:-demo}" \
  --sub "$user" --scope "$scope" "$@" > "$token_file.tmp"
mv "$token_file.tmp" "$token_file"
echo "$token_file"
