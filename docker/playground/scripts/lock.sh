#!/usr/bin/env bash
# Usage: lock.sh <path> [admin user]
# Gives <path> an ACL with no entries, which makes it admin-only. A new tenant's root lets
# every user of the tenant read and write, so this is how to take a folder away from them.
set -euo pipefail

path="${1:?usage: lock.sh <path> [admin user]}"
admin_token="/root/tokens/${2:-admin}.jwt"

curl -sS --fail-with-body -X PUT "$AGENT_FS_SERVER/v1/acl" \
  -H "Authorization: Bearer $(cat "$admin_token")" \
  -H "Content-Type: application/json" \
  -d "{\"path\": \"$path\", \"entries\": []}"
echo
