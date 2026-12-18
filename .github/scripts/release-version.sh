#!/usr/bin/env bash
# The version a release run builds, and whether it publishes (release.yml, job `version`).
#
# - A pull request's dry run builds `0.0.0-pr.<n>` and checks nothing else.
# - A manual run takes INPUT_VERSION, which must be X.Y.Z or X.Y.Z-rc.N, higher than every
#   released version (older versions are not patched) and not tagged yet. It publishes only
#   when DRY_RUN is not `true`, and then only from main.
#
# It also finds the previous version, where the release notes start: the newest tag, or for a
# release (not an rc) the newest release, so a release's notes cover its rcs too.
#
# Env: GITHUB_EVENT_NAME, GITHUB_REF, GITHUB_SHA, INPUT_VERSION, DRY_RUN, PR_NUMBER,
# GITHUB_OUTPUT, GITHUB_STEP_SUMMARY. Reads the tags from `origin`.
set -euo pipefail

SEMVER='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-rc\.(0|[1-9][0-9]*))?$'

# A key that `sort -V` orders as semver does: X.Y.Z-rc.N comes before X.Y.Z.
key() {
  if [[ "$1" == *-rc.* ]]; then
    echo "${1%%-rc.*}.0.${1##*-rc.}"
  else
    echo "$1.1.0"
  fi
}

# The newest of the versions on stdin, or nothing.
newest() {
  local v
  while read -r v; do echo "$(key "$v") $v"; done | sort -V -k1,1 | tail -1 | cut -d' ' -f2
}

publish=false
check=true
if [ "$GITHUB_EVENT_NAME" = pull_request ]; then
  version="0.0.0-pr.$PR_NUMBER"
  check=false
else
  version=$INPUT_VERSION
  if ! [[ "$version" =~ $SEMVER ]]; then
    echo "::error::'$version' is not X.Y.Z or X.Y.Z-rc.N (no leading v)"
    exit 1
  fi
  if [ "$DRY_RUN" != true ]; then
    if [ "$GITHUB_REF" != refs/heads/main ]; then
      echo "::error::a release runs on main, not $GITHUB_REF"
      exit 1
    fi
    publish=true
  fi
fi
prerelease=false
[[ "$version" == *-* ]] && prerelease=true

tags=$(git ls-remote --tags --refs origin 'v*' | sed 's|.*refs/tags/v||' | grep -E "$SEMVER" || true)
latest=$(newest <<< "$tags")
if [ "$check" = true ]; then
  if grep -qxF "$version" <<< "$tags"; then
    echo "::error::v$version is already tagged"
    exit 1
  fi
  if [ -n "$latest" ] && [ "$(printf '%s\n%s\n' "$version" "$latest" | newest)" != "$version" ]; then
    echo "::error::$version is not higher than the latest release, $latest; older versions are not patched"
    exit 1
  fi
fi
previous=$latest
[ "$prerelease" = true ] || previous=$(grep -v -- - <<< "$tags" | newest || true)

{
  echo "version=$version"
  echo "commit=${GITHUB_SHA::12}"
  echo "publish=$publish"
  echo "prerelease=$prerelease"
  echo "previous=$previous"
} >> "$GITHUB_OUTPUT"
echo "mindmount $version from ${GITHUB_SHA::12} (previous: ${previous:-none}), publish: $publish, pre-release: $prerelease" \
  | tee -a "$GITHUB_STEP_SUMMARY"
