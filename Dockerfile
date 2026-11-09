# syntax=docker/dockerfile:1.7
# One release build serves both images: the server image (the default, last stage) and the
# FUSE mount sidecar (`--target mount`). The mount feature only adds the `mount` subcommand.
FROM rust:1.99.1-bookworm AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,id=agent-fs-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=agent-fs-target,target=/src/target,sharing=locked \
    cargo build --locked --release -p agent-fs-cli --features mount \
 && cp target/release/agent-fs /agent-fs

FROM debian:bookworm-slim AS mount
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates fuse3 \
 && rm -rf /var/lib/apt/lists/* \
 && echo user_allow_other >> /etc/fuse.conf
COPY --from=build /agent-fs /usr/local/bin/agent-fs
ENTRYPOINT ["agent-fs"]
CMD ["mount", "/shared/fs"]

FROM debian:bookworm-slim AS server
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* \
 && useradd --uid 10001 --user-group --no-create-home agentfs
COPY --from=build /agent-fs /usr/local/bin/agent-fs
# `serve` needs no privileges. The mount stage stays root: FUSE needs SYS_ADMIN.
# Numeric, so a runtime (Kubernetes `runAsNonRoot`) can check it is not root.
USER 10001:10001
EXPOSE 7070
EXPOSE 9464
ENTRYPOINT ["agent-fs"]
CMD ["serve"]
