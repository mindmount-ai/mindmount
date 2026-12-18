#!/usr/bin/env bash
# Writes a release's notes: .github/release-notes.md with ${VERSION} filled in, then the
# changes, which GitHub generates from the titles of the pull requests merged since PREVIOUS
# (build.yml's `assemble` and release.yml's `notes`).
#
# With GENERATE=false (a build), the changes are a placeholder: generating them needs a token
# with `contents: write`, which only release.yml's `notes` job holds. With GENERATE=true, a run
# that publishes fails if they cannot be generated; a dry run warns and keeps the placeholder.
#
# Usage: release-notes.sh <out-file>
# Env: VERSION, PREVIOUS (may be empty), GENERATE, PUBLISH, GH_TOKEN, GITHUB_REPOSITORY,
# GITHUB_SHA.
set -euo pipefail

out=$1
placeholder=$'\n## What\'s Changed\n\n(generated at release)\n'

envsubst "\${VERSION}" < .github/release-notes.md > "$out"
if grep -nF "\${" "$out"; then
  echo "::error::the release notes still hold a placeholder"
  exit 1
fi

if [ "$GENERATE" != true ]; then
  printf '%s' "$placeholder" >> "$out"
  exit 0
fi

args=(-f "tag_name=v$VERSION" -f "target_commitish=$GITHUB_SHA")
[ -n "$PREVIOUS" ] && args+=(-f "previous_tag_name=v$PREVIOUS")
if changes=$(gh api "repos/$GITHUB_REPOSITORY/releases/generate-notes" "${args[@]}" --jq .body); then
  printf '\n%s\n' "$changes" >> "$out"
elif [ "$PUBLISH" = true ]; then
  echo "::error::GitHub could not generate the changes"
  exit 1
else
  # A fork's pull request gets a read-only token.
  echo "::warning::the changes were not generated; a release adds them"
  printf '%s' "$placeholder" >> "$out"
fi
