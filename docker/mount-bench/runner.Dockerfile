# The benchmark runner: node for npm and the suite, git for the git steps, GNU grep and find.
# No sudo and no procps: the suite's watchdog uses bash job control and kill.
FROM node:24-bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git \
    && rm -rf /var/lib/apt/lists/*
ENV NPM_CONFIG_UPDATE_NOTIFIER=false
