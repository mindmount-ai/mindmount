#!/usr/bin/env bash
# Publishes the images build.yml built and tested (release.yml, job `publish`). Nothing is
# rebuilt: for each image, the OCI archive of each architecture is pushed by digest, untagged
# (skopeo, --preserve-digests, so the registry holds exactly the tested manifest), and then one
# multi-arch index joins them under the version and, unless a pre-release, `latest`.
#
# Writes `mindmount_server` and `mindmount` (the index digests) to GITHUB_OUTPUT, for the
# provenance attestations.
#
# Usage: release-push-images.sh <images-dir>
# Env: REGISTRY (ghcr.io/<owner>), VERSION, PRERELEASE, SKOPEO_IMAGE (pinned by digest); a
# Docker login to the registry (docker/login-action), which skopeo reads.
set -euo pipefail

dir=$(cd "$1" && pwd)
ARCHES=(amd64 arm64)

skopeo() {
  docker run --rm -v "$dir:/images:ro" -v "$HOME/.docker/config.json:/auth.json:ro" \
    "$SKOPEO_IMAGE" "$@"
}

# The digest of the single image manifest in an OCI archive.
manifest_digest() {
  local count
  count=$(tar -xOf "$1" index.json | jq '.manifests | length')
  if [ "$count" != 1 ]; then
    echo "::error::$1 holds $count manifests, expected one" >&2
    exit 1
  fi
  tar -xOf "$1" index.json | jq -r '.manifests[0].digest'
}

for image in mindmount-server mindmount; do
  sources=()
  for arch in "${ARCHES[@]}"; do
    digest=$(manifest_digest "$dir/$image-$arch.tar")
    skopeo copy --quiet --preserve-digests --authfile /auth.json \
      "oci-archive:/images/$image-$arch.tar" "docker://$REGISTRY/$image@$digest"
    echo "pushed $REGISTRY/$image@$digest ($arch)"
    sources+=("$REGISTRY/$image@$digest")
  done

  tags=(-t "$REGISTRY/$image:$VERSION")
  [ "$PRERELEASE" = true ] || tags+=(-t "$REGISTRY/$image:latest")
  docker buildx imagetools create "${tags[@]}" "${sources[@]}"
  index=$(docker buildx imagetools inspect "$REGISTRY/$image:$VERSION" --format '{{json .Manifest}}' | jq -r .digest)
  echo "${image//-/_}=$index" >> "$GITHUB_OUTPUT"
  echo "$REGISTRY/$image:$VERSION $index" | tee -a "$GITHUB_STEP_SUMMARY"
done
