#!/usr/bin/env bash
# Builds the fixtures folder the suite reads: the npm lockfiles and an installed node_modules,
# the notes tree, the git repository and facts.json. The only step that uses the network.
# The npm cache (/npm-cache) survives between runs; DEST is always built from scratch.
# Usage: prepare.sh [--smoke] DEST    (--smoke: the small npm pair, 200 notes, a generated repository)
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"

NPM_CACHE=/npm-cache
INLINE_LIMIT_BYTES=262144
FULL_NOTES=5000
SMOKE_NOTES=200

usage() { echo "usage: prepare.sh [--smoke] DEST" >&2; exit 2; }

set_name=full
if [[ ${1:-} == --smoke ]]; then set_name=smoke; shift; fi
[[ $# -eq 1 ]] || usage
mkdir -p "$1"
dest="$(cd "$1" && pwd)"

npm_source="$here/npm"
notes=$FULL_NOTES
fetch_args=()
if [[ $set_name == smoke ]]; then
  npm_source="$here/npm/smoke"
  notes=$SMOKE_NOTES
  fetch_args=(--smoke)
fi

# The npm flags of every call in the benchmark, except that the warm-up may download.
npm_flags=(--no-audit --no-fund --ignore-scripts --no-bin-links --loglevel=error --cache "$NPM_CACHE")

rm -rf "${dest:?}"/{npm,source,git,notes.env,facts.json}
mkdir -p "$dest/npm/v1" "$dest/npm/v2" "$dest/source/npm"
for version in v1 v2; do
  cp "$npm_source/$version/package.json" "$npm_source/$version/package-lock.json" "$dest/npm/$version/"
done

# npm ci fills the cache with every package of a lockfile; the tree itself is thrown away.
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
for version in v1 v2; do
  rm -rf "${work:?}/app"
  mkdir "$work/app"
  cp "$dest/npm/$version/package.json" "$dest/npm/$version/package-lock.json" "$work/app/"
  (cd "$work/app" && npm ci --prefer-offline "${npm_flags[@]}" > /dev/null)
done

# The source of the cp -r step: v1 installed from the warm cache.
cp "$dest/npm/v1/package.json" "$dest/npm/v1/package-lock.json" "$dest/source/npm/"
(cd "$dest/source/npm" && npm ci --offline "${npm_flags[@]}" > /dev/null)

"$here/notes/gen.sh" "$dest/source/notes" "$notes"
printf 'BENCH_PHRASE=%q\n' "$("$here/notes/gen.sh" --phrase)" > "$dest/notes.env"

"$here/git/fetch.sh" "${fetch_args[@]}" "$dest/git"
# shellcheck disable=SC1091
source "$dest/git/refs.env"
repo="$dest/git/repo.git"

# ref_facts REF: {"files":N,"over_inline":N} for the files of the tag's tree.
ref_facts() {
  git -C "$repo" ls-tree -r -l "$1" \
    | awk -v limit="$INLINE_LIMIT_BYTES" '{ n++; if ($4 > limit) over++ } END { printf "{\"files\":%d,\"over_inline\":%d}", n, over }'
}

npm_files=$(find "$dest/source/npm/node_modules" -type f | wc -l)
npm_over=$(find "$dest/source/npm/node_modules" -type f -size +"$INLINE_LIMIT_BYTES"c | wc -l)
git_objects=$(git -C "$repo" rev-list --objects --all | wc -l)
notes_files=$(find "$dest/source/notes" -type f | wc -l)

printf '{"set":"%s","npm":{"files":%d,"over_inline":%d},"git":{"objects":%d,"refs":{"%s":%s,"%s":%s}},"notes":{"files":%d}}\n' \
  "$set_name" "$npm_files" "$npm_over" "$git_objects" \
  "$BENCH_GIT_REF" "$(ref_facts "$BENCH_GIT_REF")" "$BENCH_GIT_REF2" "$(ref_facts "$BENCH_GIT_REF2")" \
  "$notes_files" > "$dest/facts.json"
