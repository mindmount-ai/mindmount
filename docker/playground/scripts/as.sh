#!/usr/bin/env bash
# Usage: as.sh <user> <mindmount command...>
# Runs the mindmount CLI as <user>, with the token from mint-token.sh. Examples:
#   as.sh admin acl set /secret                 # no entries: admin-only
#   as.sh admin acl set /secret user:bob=r      # bob may read
#   as.sh bob ls /
set -euo pipefail

user="${1:?usage: as.sh <user> <mindmount command...>}"
shift
token_file="/root/tokens/$user.jwt"
[[ -f "$token_file" ]] || { echo "no $token_file: run mint-token.sh $user first" >&2; exit 1; }

MINDMOUNT_TOKEN="$(cat "$token_file")" exec mindmount "$@"
