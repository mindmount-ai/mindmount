# The bench runner: node for the suite and its reports, git for the git scenario.
FROM node:24-bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates git procps sudo \
  && rm -rf /var/lib/apt/lists/*
# The suite runs as node (uid 1000) and needs root only to empty the page cache before the local
# cold grep: one root-owned script, one sudo rule.
RUN printf '#!/bin/sh\nsync\necho 3 > /proc/sys/vm/drop_caches\n' > /usr/local/bin/drop-caches \
  && chmod 755 /usr/local/bin/drop-caches \
  && echo 'node ALL=(root) NOPASSWD: /usr/local/bin/drop-caches' > /etc/sudoers.d/drop-caches \
  && chmod 440 /etc/sudoers.d/drop-caches
ENV NPM_CONFIG_UPDATE_NOTIFIER=false
