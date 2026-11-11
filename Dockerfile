# syntax=docker/dockerfile:1.7
# One release build serves both images: the server image (the default, last stage) and the
# FUSE mount sidecar (`--target mount`). The mount feature only adds the `mount` subcommand.
FROM rust:1.99.1-bookworm AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,id=mindmount-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=mindmount-target,target=/src/target,sharing=locked \
    cargo build --locked --release -p mindmount-cli --features mount \
 && cp target/release/mindmount /mindmount

FROM debian:bookworm-slim AS mount
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates fuse3 \
 && rm -rf /var/lib/apt/lists/* \
 && echo user_allow_other >> /etc/fuse.conf
COPY --from=build /mindmount /usr/local/bin/mindmount
ENTRYPOINT ["mindmount"]
CMD ["mount", "/shared/fs"]

FROM debian:bookworm-slim AS server
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* \
 && useradd --uid 10001 --user-group --no-create-home mindmount
COPY --from=build /mindmount /usr/local/bin/mindmount
# `serve` needs no privileges. The mount stage stays root: FUSE needs SYS_ADMIN.
# Numeric, so a runtime (Kubernetes `runAsNonRoot`) can check it is not root.
USER 10001:10001
EXPOSE 7070
EXPOSE 9464
ENTRYPOINT ["mindmount"]
CMD ["serve"]
