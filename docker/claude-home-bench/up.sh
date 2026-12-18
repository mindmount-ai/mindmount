#!/usr/bin/env bash
# Starts the stack (Postgres, RustFS, toxiproxy in Docker; servers A and B natively) and mounts
# three FUSE mounts under $STATE: mnt-local (server A), mnt-cloud and mnt-cloud-tuned (server B).
# The mounts run through sudo: `mindmount mount` always asks for allow_other, which fusermount3
# refuses to other users unless /etc/fuse.conf has user_allow_other. Entries show as the caller's.
set -euo pipefail
cd "$(dirname "$0")"
REPO=$(git rev-parse --show-toplevel)
BIN=$REPO/target/release
STATE=${STATE:-/tmp/claude-home-bench}
mkdir -p "$STATE/logs"
export AWS_ACCESS_KEY_ID=mindmountdev AWS_SECRET_ACCESS_KEY=mindmountdevsecret AWS_REGION=us-east-1 NO_COLOR=1

(cd "$REPO" && cargo build --release -p mindmount-server -p mindmount-cli)
docker compose -f compose.yaml up -d --wait

# Cloud-like toxics as in docker/mount-bench/suite/toxics.mjs: downstream latency, Postgres 1 ms, S3 20 ms.
API=http://127.0.0.1:8474
proxy() { # name listen upstream
  curl -sf -X DELETE "$API/proxies/$1" >/dev/null || true
  curl -sf -X POST "$API/proxies" -H 'content-type: application/json' \
    -d "{\"name\":\"$1\",\"listen\":\"$2\",\"upstream\":\"$3\",\"enabled\":true}" >/dev/null
}
toxic() { # proxy latency_ms
  curl -sf -X POST "$API/proxies/$1/toxics" -H 'content-type: application/json' \
    -d "{\"name\":\"$1-latency\",\"type\":\"latency\",\"stream\":\"downstream\",\"toxicity\":1,\"attributes\":{\"latency\":$2,\"jitter\":0}}" >/dev/null
}
proxy postgres 0.0.0.0:15432 postgres:5432
proxy s3 0.0.0.0:19000 s3:9000
toxic postgres 1
toxic s3 20

"$BIN/mindmount-server" migrate --database-url postgres://postgres:postgres@127.0.0.1:5433/mindmount
for s in a b; do
  nohup "$BIN/mindmount-server" serve --config "server-$s.toml" > "$STATE/logs/server-$s.log" 2>&1 &
  echo $! > "$STATE/server-$s.pid"
done
for p in 7070 7071; do
  for _ in $(seq 1 60); do curl -sf "http://127.0.0.1:$p/ready" >/dev/null && break; sleep 0.5; done
done

mount_one() { # name port [config]
  local extra=${3:+--config $PWD/$3}
  sudo env NO_COLOR=1 bash -c "nohup '$BIN/mindmount' mount '$STATE/mnt-$1' --server http://127.0.0.1:$2 \
    --tenant default --uid $(id -u) --gid $(id -g) --cache-dir '$STATE/cache-$1' $extra \
    > '$STATE/logs/mount-$1.log' 2>&1 & echo \$! > '$STATE/mount-$1.pid'"
  for _ in $(seq 1 40); do mountpoint -q "$STATE/mnt-$1" && [ -r "$STATE/mnt-$1/.mindmount/status" ] && break; sleep 0.5; done
  mountpoint -q "$STATE/mnt-$1" && echo "mnt-$1 mounted" || { echo "mnt-$1 NOT mounted"; exit 1; }
}
mount_one local 7070
mount_one cloud 7071
mount_one cloud-tuned 7071 mount-tuned.toml
