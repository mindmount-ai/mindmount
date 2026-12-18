#!/usr/bin/env bash
# Smoke test of one architecture's release images, from the OCI archives a release would push
# (build.yml, job `images`):
# - loads both archives into Docker (through skopeo: `docker load` does not read OCI archives on
#   every Docker version);
# - `--version` in each image prints the expected version and commit;
# - `mindmount-server migrate` applies the schema to an empty Postgres, then runs again as a
#   no-op, so the server binary starts, links and reaches a database from inside its image.
#
# Usage: release-smoke-images.sh <images-dir> <arch>
# Env: VERSION, COMMIT, SKOPEO_IMAGE (pinned by digest), DATABASE_URL (an empty database the
# host network reaches).
set -euo pipefail

dir=$(cd "$1" && pwd)
arch=$2

skopeo() {
  docker run --rm -v "$dir:/images:ro" -v /var/run/docker.sock:/var/run/docker.sock \
    "$SKOPEO_IMAGE" "$@"
}

check_version() {
  local image=$1 bin=$2 actual expected
  expected="$bin $VERSION (commit $COMMIT)"
  actual=$(docker run --rm "$image" --version)
  if [ "$actual" != "$expected" ]; then
    echo "::error::$image --version printed '$actual', expected '$expected'"
    exit 1
  fi
  echo "$image: $actual"
}

for image in mindmount-server mindmount; do
  skopeo copy --quiet "oci-archive:/images/$image-$arch.tar" "docker-daemon:smoke/$image:$arch"
  actual_arch=$(docker image inspect "smoke/$image:$arch" --format '{{.Architecture}}')
  if [ "$actual_arch" != "$arch" ]; then
    echo "::error::$image-$arch.tar holds a $actual_arch image"
    exit 1
  fi
done

check_version "smoke/mindmount-server:$arch" mindmount-server
check_version "smoke/mindmount:$arch" mindmount

for run in first second; do
  echo "migrate, $run run:"
  docker run --rm --network host -e "MINDMOUNT_MIGRATE_DATABASE_URL=$DATABASE_URL" \
    "smoke/mindmount-server:$arch" migrate
done
echo "images for $arch: --version and migrate passed" >> "${GITHUB_STEP_SUMMARY:-/dev/null}"
