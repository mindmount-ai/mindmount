#!/usr/bin/env bash
# Builds the fixtures folder run-suite.sh reads (BENCH_FIXTURES_DIR): the npm lockfiles, an npm
# cache warmed for both lockfiles, and the git repository. The only step that uses the network.
# Usage: prepare.sh DEST     (BENCH_SMOKE=1: the smoke npm pair and the generated git repository)
if ((BASH_VERSINFO[0] < 5)); then echo "prepare.sh: needs bash 5 (this is bash $BASH_VERSION)" >&2; exit 1; fi
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"

[[ $# -eq 1 ]] || { echo "usage: prepare.sh DEST" >&2; exit 2; }
mkdir -p "$1"
dest="$(cd "$1" && pwd)"

npm_pair=("$here/npm/v1" "$here/npm/v2")
fetch_args=()
if [[ ${BENCH_SMOKE:-0} == 1 ]]; then
  npm_pair=("$here/npm/smoke/v1" "$here/npm/smoke/v2")
  fetch_args=(--smoke)
fi

cp -R "$here/npm" "$dest/"

# npm ci fills the cache with every package of the lockfile; the tree itself is thrown away.
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
for lockfiles in "${npm_pair[@]}"; do
  rm -rf "${work:?}/app"
  mkdir "$work/app"
  cp "$lockfiles/package.json" "$lockfiles/package-lock.json" "$work/app/"
  (cd "$work/app" && npm ci --ignore-scripts --no-audit --no-fund --no-update-notifier --loglevel=error --cache "$dest/npm-cache" > /dev/null)
done

"$here/git/fetch.sh" "${fetch_args[@]}" "$dest/git"
