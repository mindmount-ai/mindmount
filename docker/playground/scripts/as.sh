#!/usr/bin/env bash
# Usage: as.sh <user> <mindmount command...>
# Runs the mindmount CLI as <user>, with the token minted on the host (README, "From the host"). Examples:
#   as.sh admin acl set /secret                 # no entries: admin-only
#   as.sh admin acl set /secret user:bob=r      # bob may read
#   as.sh bob ls /
set -euo pipefail

user="${1:?usage: as.sh <user> <mindmount command...>}"
shift
token_file="/root/tokens/$user.jwt"
[[ -f "$token_file" ]] || { echo "no $token_file: mint it on the host: docker compose -f docker/playground/docker-compose.yaml run --rm token $user" >&2; exit 1; }

MINDMOUNT_TOKEN="$(cat "$token_file")" exec mindmount "$@"
