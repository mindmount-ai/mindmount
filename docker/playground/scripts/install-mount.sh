#!/usr/bin/env bash
# Installs the mount on this Ubuntu box, like on any Linux machine.
set -euo pipefail

# fuse3: `fusermount3`, which attaches the mount. ca-certificates: the HTTP client loads the
# system's CA certificates at startup, even for an http:// server. curl: for grant.sh.
apt-get update -qq
apt-get install -y -qq fuse3 ca-certificates curl >/dev/null
install -m 755 /opt/agent-fs/agent-fs /usr/local/bin/agent-fs
echo "installed /usr/local/bin/agent-fs"
