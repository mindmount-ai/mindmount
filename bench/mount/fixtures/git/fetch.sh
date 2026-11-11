#!/usr/bin/env bash
# Fetches the git scenario's repository into DEST/repo.git (bare, only the two tags) and writes
# DEST/refs.env, which run-suite.sh sources.
# Usage: fetch.sh DEST            the pinned fastapi tags (network)
#        fetch.sh --smoke DEST    a generated 50-file repository with tags smoke-v1, smoke-v2 and
#                                 smoke-empty (a root commit with an empty tree)
# BENCH_GIT_URL, BENCH_GIT_REF and BENCH_GIT_REF2 override the repository and the two tags; the
# pinned commit SHAs are checked only for the pinned repository and tags.
set -euo pipefail

PINNED_URL=https://github.com/fastapi/fastapi.git
PINNED_REF=0.162.4
PINNED_REF_COMMIT=e10178c18d8dc2dcc21a70e14152253abc4a4e2f
PINNED_REF2=0.150.0
PINNED_REF2_COMMIT=03002a00b48335fdd8159edb7920157b508d8c15
SMOKE_FILES=50
SMOKE_FOLDERS=5
# Git's mode for a symlink. The mount cannot create symlinks (until MT4), so a tree with one
# would fail the clone for a reason the bench does not measure.
SYMLINK_MODE=120000
# Fixed identity and dates make the smoke repository's commits the same on every run.
export GIT_AUTHOR_NAME=bench GIT_AUTHOR_EMAIL=bench@example.invalid GIT_AUTHOR_DATE="2026-01-01T00:00:00Z"
export GIT_COMMITTER_NAME=bench GIT_COMMITTER_EMAIL=bench@example.invalid GIT_COMMITTER_DATE="2026-01-01T00:00:00Z"

usage() { echo "usage: fetch.sh [--smoke] DEST" >&2; exit 2; }
fail() { echo "fetch.sh: $*" >&2; exit 1; }

smoke=false
if [[ ${1:-} == --smoke ]]; then smoke=true; shift; fi
[[ $# -eq 1 ]] || usage
dest=$1
repo="$dest/repo.git"
git_with_config=(git -c init.defaultBranch=main -c commit.gpgsign=false -c tag.gpgsign=false)

# write_smoke_files DIR VERSION: SMOKE_FILES small text files in SMOKE_FOLDERS folders.
write_smoke_files() {
  local dir=$1 version=$2 i folder
  for ((i = 0; i < SMOKE_FILES; i++)); do
    folder="$dir/pkg-$((i % SMOKE_FOLDERS))"
    mkdir -p "$folder"
    printf 'file %d, version %s\n%s\n' "$i" "$version" "smoke fixture line for the git scenario" > "$folder/file-$i.txt"
  done
}

make_smoke_source() {
  local work=$1 empty_tree empty_commit
  "${git_with_config[@]}" init --quiet "$work"
  write_smoke_files "$work" 1
  "${git_with_config[@]}" -C "$work" add -A
  "${git_with_config[@]}" -C "$work" commit --quiet -m "smoke v1"
  "${git_with_config[@]}" -C "$work" tag smoke-v1
  write_smoke_files "$work" 2
  "${git_with_config[@]}" -C "$work" commit --quiet -am "smoke v2"
  "${git_with_config[@]}" -C "$work" tag smoke-v2
  empty_tree=$("${git_with_config[@]}" -C "$work" mktree < /dev/null)
  empty_commit=$("${git_with_config[@]}" -C "$work" commit-tree "$empty_tree" -m "smoke empty")
  "${git_with_config[@]}" -C "$work" tag smoke-empty "$empty_commit"
}

# fetch_tags URL REF...: only the named tags, into the bare repository (it has no branch).
fetch_tags() {
  local url=$1 ref refspecs=()
  shift
  for ref in "$@"; do refspecs+=("refs/tags/$ref:refs/tags/$ref"); done
  "${git_with_config[@]}" init --quiet --bare "$repo"
  "${git_with_config[@]}" -C "$repo" fetch --quiet --no-tags "$url" "${refspecs[@]}"
}

check_commit() {
  local ref=$1 expected=$2 actual
  actual=$(git -C "$repo" rev-parse "$ref^{commit}")
  [[ $actual == "$expected" ]] || fail "tag $ref is commit $actual, expected the pinned $expected"
}

refuse_symlinks() {
  local ref=$1 symlinks
  symlinks=$(git -C "$repo" ls-tree -r "$ref" | awk -v mode="$SYMLINK_MODE" '$1 == mode { print $4 }')
  [[ -z $symlinks ]] || fail "tag $ref tracks symlinks, which the mount cannot create: ${symlinks//$'\n'/, }"
}

mkdir -p "$dest"
if $smoke; then
  ref=${BENCH_GIT_REF:-smoke-v1}
  ref2=${BENCH_GIT_REF2:-smoke-v2}
  work=$(mktemp -d)
  trap 'rm -rf "$work"' EXIT
  make_smoke_source "$work"
  fetch_tags "$work" smoke-v1 smoke-v2 smoke-empty
else
  url=${BENCH_GIT_URL:-$PINNED_URL}
  ref=${BENCH_GIT_REF:-$PINNED_REF}
  ref2=${BENCH_GIT_REF2:-$PINNED_REF2}
  fetch_tags "$url" "$ref" "$ref2"
  if [[ $url == "$PINNED_URL" ]]; then
    [[ $ref != "$PINNED_REF" ]] || check_commit "$ref" "$PINNED_REF_COMMIT"
    [[ $ref2 != "$PINNED_REF2" ]] || check_commit "$ref2" "$PINNED_REF2_COMMIT"
  fi
fi
refuse_symlinks "$ref"
refuse_symlinks "$ref2"
printf 'BENCH_GIT_REF=%q\nBENCH_GIT_REF2=%q\n' "$ref" "$ref2" > "$dest/refs.env"
