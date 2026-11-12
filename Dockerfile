# syntax=docker/dockerfile:1.7
# One build serves both images: the server image (the default, last stage) and the FUSE mount
# sidecar (`--target mount`). The mount feature only adds the `mount` subcommand.
#
# BINARY_SOURCE picks where the binary comes from: `build` compiles it here (release), and
# `prebuilt` copies a binary built elsewhere from the `mindmount-binary` build context. CI's
# mount end-to-end job uses `prebuilt` with the binary its check job already built, so the
# workspace compiles once per run. A prebuilt binary must be linked against glibc no newer
# than the runtime images' (Debian trixie, 2.41); GitHub's Ubuntu 24.04 runners have 2.39.
ARG BINARY_SOURCE=build

FROM rust:1.99.1-trixie AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,id=mindmount-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=mindmount-target,target=/src/target,sharing=locked \
    cargo build --locked --release -p mindmount-cli --features mount \
 && cp target/release/mindmount /mindmount

FROM scratch AS prebuilt
COPY --from=mindmount-binary --chmod=0755 mindmount /mindmount

# BuildKit builds only the stages the target needs, so the other source is never touched.
FROM ${BINARY_SOURCE} AS binary

FROM debian:trixie-slim AS mount
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates fuse3 \
 && rm -rf /var/lib/apt/lists/* \
 && echo user_allow_other >> /etc/fuse.conf
COPY --from=binary /mindmount /usr/local/bin/mindmount
ENTRYPOINT ["mindmount"]
CMD ["mount", "/shared/fs"]

FROM debian:trixie-slim AS server
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* \
 && useradd --uid 10001 --user-group --no-create-home mindmount
COPY --from=binary /mindmount /usr/local/bin/mindmount
# `serve` needs no privileges. The mount stage stays root: FUSE needs SYS_ADMIN.
# Numeric, so a runtime (Kubernetes `runAsNonRoot`) can check it is not root.
USER 10001:10001
EXPOSE 7070
EXPOSE 9464
ENTRYPOINT ["mindmount"]
CMD ["serve"]
