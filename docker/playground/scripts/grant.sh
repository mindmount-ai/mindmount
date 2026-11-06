#!/usr/bin/env bash
# Usage: grant.sh <path> <user> <read|write> [admin user]
# Sets the ACL of <path> to one entry for <user>, using the admin's token
# (/root/tokens/<admin>.jwt; admin user defaults to "admin"). This replaces the path's
# entries; it does not add to them.
set -euo pipefail

path="${1:?usage: grant.sh <path> <user> <read|write> [admin user]}"
user="${2:?usage: grant.sh <path> <user> <read|write> [admin user]}"
access="${3:?usage: grant.sh <path> <user> <read|write> [admin user]}"
admin_token="/root/tokens/${4:-admin}.jwt"

case "$access" in
  read) can_write=false ;;
  write) can_write=true ;;
  *) echo "access must be read or write" >&2; exit 1 ;;
esac

curl -sS --fail-with-body -X PUT "$AGENT_FS_SERVER/v1/acl" \
  -H "Authorization: Bearer $(cat "$admin_token")" \
  -H "Content-Type: application/json" \
  -d "{\"path\": \"$path\", \"entries\": [{\"principal_type\": \"user\", \"principal_id\": \"$user\", \"can_read\": true, \"can_write\": $can_write}]}"
echo
