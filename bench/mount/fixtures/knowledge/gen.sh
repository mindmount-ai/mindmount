#!/usr/bin/env bash
# Writes the grep scenario's knowledge folder: FILES markdown files of about 1.3 KB in FILES/10
# folders, every 100th file containing the phrase. The output is the same on every run and
# platform (its own random generator, not awk's rand()).
# Usage: gen.sh DEST FILES
#        gen.sh --phrase      prints the phrase the grep steps search for
set -euo pipefail

PHRASE="the bench needle phrase zq7"
FILES_PER_FOLDER=10
PHRASE_EVERY=100
FILE_BYTES=1300

usage() { echo "usage: gen.sh DEST FILES | gen.sh --phrase" >&2; exit 2; }

if [[ ${1:-} == --phrase ]]; then
  printf '%s\n' "$PHRASE"
  exit 0
fi
[[ $# -eq 2 && $2 =~ ^[1-9][0-9]*$ ]] || usage
dest=$1
files=$2
folders=$(((files + FILES_PER_FOLDER - 1) / FILES_PER_FOLDER))

# One mkdir and one awk for the whole tree: a subprocess per file would dominate the set-up.
folder_paths=()
for ((i = 0; i < folders; i++)); do
  printf -v folder '%s/folder-%04d' "$dest" "$i"
  folder_paths+=("$folder")
done
mkdir -p "${folder_paths[@]}"

awk -v dest="$dest" -v files="$files" -v folders="$folders" -v phrase="$PHRASE" \
  -v every="$PHRASE_EVERY" -v bytes="$FILE_BYTES" '
  # Park-Miller generator: every product stays below 2^53, so awk doubles keep it exact.
  function next_random() { seed = (seed * 16807) % 2147483647; return seed }
  function word() { return words[next_random() % word_count + 1] }
  BEGIN {
    word_count = split("agent file folder mount server request cache upload version snapshot " \
      "tenant policy audit index query batch stream token latency budget review release " \
      "deploy rollback metric schema migration storage bucket object prefix lock queue " \
      "worker retry backoff limit quota owner reader writer note draft summary decision", words, " ")
    seed = 42
    for (n = 1; n <= files; n++) {
      path = sprintf("%s/folder-%04d/note-%05d.md", dest, (n - 1) % folders, n)
      text = sprintf("# Note %d\n\n", n)
      if (n % every == 0) text = text "This note records " phrase " for the search.\n\n"
      line = ""
      while (length(text) + length(line) < bytes) {
        line = line word() " "
        if (length(line) > 72) { text = text line "\n"; line = "" }
      }
      printf "%s%s\n", text, line > path
      close(path)
    }
  }'
