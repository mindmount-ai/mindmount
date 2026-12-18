#!/usr/bin/env bash
# Creates or updates the repository's issue labels. Safe to run again: --force updates a label
# that exists. Run once by a maintainer:
#   GH_REPO=mindmount-ai/mindmount .github/labels.sh
set -euo pipefail

label() { gh label create "$1" --color "$2" --description "$3" --force; }

label "bug"              d73a4a "Something does not work as documented"
label "enhancement"      a2eeef "A new feature or an improvement"
label "docs"             0075ca "The README, the guides or the specs"
label "good first issue" 7057ff "A small, well-defined change for a first contribution"
label "help wanted"      008672 "Maintainers would welcome a contribution"
label "mount"            fbca04 "The mount: FUSE or NFS backend"
label "server"           1d76db "The HTTP server, its storage and the Helm chart"
label "macos"            bfd4f2 "Specific to macOS"
