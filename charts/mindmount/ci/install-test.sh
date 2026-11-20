#!/usr/bin/env bash
# Installs the chart on a cluster that kubectl and helm already point at, with Postgres and
# RustFS from fixtures.yaml, then checks that the migrate hook ran, the server is ready and a
# file written through the API reads back, before and after an upgrade.
#
#   IMAGE_REPOSITORY=mindmount-server IMAGE_TAG=ci charts/mindmount/ci/install-test.sh
#
# The image must already be on the cluster's nodes (`kind load docker-image`).
set -euo pipefail

: "${IMAGE_REPOSITORY:?set IMAGE_REPOSITORY}"
: "${IMAGE_TAG:?set IMAGE_TAG}"
NAMESPACE="${NAMESPACE:-mindmount-ci}"
RELEASE="${RELEASE:-ci}"
CHART_DIR="$(cd "$(dirname "$0")/.." && pwd)"
LOCAL_PORT="${LOCAL_PORT:-17070}"
pf_pid=""
PF_LOG="$(mktemp)"

log() { printf '\n== %s\n' "$*"; }
kc() { kubectl --namespace "$NAMESPACE" "$@"; }

diagnose() {
  log "diagnostics"
  kc get all,job 2>&1 || true
  kc describe pods 2>&1 | tail -60 || true
  for job in $(kc get job -o name 2>/dev/null); do kc logs "$job" --all-containers --tail=50 2>&1 || true; done
  kc logs "deployment/$RELEASE-mindmount" --tail=80 2>&1 || true
}
cleanup() {
  [ -z "$pf_pid" ] || kill "$pf_pid" 2>/dev/null || true
  [ "${KEEP:-0}" = 1 ] || kubectl delete namespace "$NAMESPACE" --wait=false >/dev/null 2>&1 || true
}
trap 'status=$?; [ "$status" = 0 ] || diagnose; cleanup; exit "$status"' EXIT

log "fixtures"
kubectl create namespace "$NAMESPACE"
kc apply -f "$CHART_DIR/ci/fixtures.yaml"
kc rollout status deployment/postgres deployment/s3 --timeout=180s

log "secrets, made before the install: the migrate hook runs before the chart's resources exist"
kc create secret generic mindmount-migrate \
  --from-literal=MINDMOUNT_MIGRATE_DATABASE_URL='postgres://postgres:owner-pass@postgres:5432/mindmount'
kc create secret generic mindmount-server \
  --from-literal=MINDMOUNT_DATABASE_URL='postgres://mindmount_server:server-pass@postgres:5432/mindmount' \
  --from-literal=AWS_ACCESS_KEY_ID=mindmountdev \
  --from-literal=AWS_SECRET_ACCESS_KEY=mindmountdevsecret

install() {
  helm "$1" "$RELEASE" "$CHART_DIR" --namespace "$NAMESPACE" \
    -f "$CHART_DIR/ci/install-values.yaml" \
    --set "image.repository=$IMAGE_REPOSITORY" --set "image.tag=$IMAGE_TAG" \
    --wait --timeout 300s "${@:2}"
}

# Forwards a local port to the Service, again when the forward dies (a pod that was replaced
# by the rollout can take it down), and returns once /ready answers.
start_port_forward() {
  for attempt in $(seq 1 10); do
    # Not through `kc`: the background job must be kubectl itself, so `kill` stops it.
    kubectl --namespace "$NAMESPACE" port-forward "service/$RELEASE-mindmount" "$LOCAL_PORT:7070" >"$PF_LOG" 2>&1 &
    pf_pid=$!
    for _ in $(seq 1 10); do
      curl -fsS "http://localhost:$LOCAL_PORT/ready" >/dev/null 2>&1 && return 0
      kill -0 "$pf_pid" 2>/dev/null || break
      sleep 1
    done
    kill "$pf_pid" 2>/dev/null || true; wait "$pf_pid" 2>/dev/null || true
    echo "port-forward attempt $attempt failed: $(tail -2 "$PF_LOG")" >&2
    sleep 2
  done
  pf_pid=""
  echo "the server never answered /ready through the port-forward" >&2
  return 1
}

# Writes a file and reads it back. A second name, when given, must still read back as written
# earlier (the data survives an upgrade).
check_file_round_trip() {
  local name=$1 earlier=${2:-} body="chart test $1"
  start_port_forward
  printf '%s' "$body" | curl -fsS -T - "http://localhost:$LOCAL_PORT/v1/files/chart-test/$name.txt" >/dev/null
  local got
  got=$(curl -fsS "http://localhost:$LOCAL_PORT/v1/files/chart-test/$name.txt")
  [ "$got" = "$body" ] || { echo "read back '$got', wanted '$body'" >&2; exit 1; }
  if [ -n "$earlier" ]; then
    got=$(curl -fsS "http://localhost:$LOCAL_PORT/v1/files/chart-test/$earlier.txt")
    [ "$got" = "chart test $earlier" ] || { echo "'$earlier' read back '$got' after the upgrade" >&2; exit 1; }
  fi
  kill "$pf_pid"; wait "$pf_pid" 2>/dev/null || true; pf_pid=""
}

log "install"
install install
# The hook Job is removed when it succeeds (hook-succeeded), so check its effect: the schema.
kc exec deploy/postgres -- psql -U postgres -d mindmount -tAc \
  "select count(*) from _sqlx_migrations where success" | grep -qv '^0$'
check_file_round_trip first

log "upgrade: the hook runs again, the rollout completes, the file is still there"
install upgrade --set podAnnotations.upgraded=yes
kc get job "$RELEASE-mindmount-migrate" >/dev/null 2>&1 \
  && { echo "the hook Job should be gone after it succeeded" >&2; exit 1; } || true
check_file_round_trip second first

log "read-only root filesystem: the pod runs with it"
kc get pod -l app.kubernetes.io/name=mindmount,app.kubernetes.io/instance="$RELEASE" \
  -o jsonpath='{.items[0].spec.containers[0].securityContext.readOnlyRootFilesystem}' | grep -q true

log "ok"
