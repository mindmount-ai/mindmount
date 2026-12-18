# syntax=docker/dockerfile:1.7
# One build stage compiles both binaries; each image holds one: the server image (the default,
# last stage) holds `mindmount-server`, the FUSE mount sidecar (`--target mount`) holds `mindmount`.
#
# BINARY_SOURCE picks where the binaries come from: `build` compiles them here (release), and
# `prebuilt` copies both from the `mindmount-binary` build context. CI's mount end-to-end job uses
# `prebuilt` with the binaries its check job already built, so the workspace compiles once per
# run. Prebuilt binaries must be linked against glibc no newer than the runtime images' (Debian
# trixie, 2.41); GitHub's Ubuntu 24.04 runners have 2.39.
ARG BINARY_SOURCE=build
# CARGO_PROFILE is the cargo profile the `build` source compiles with: `release` by default, so
# local images and the end-to-end and benchmark stacks build quickly; the release workflow passes
# `dist` (fat LTO, stripped). MINDMOUNT_VERSION and MINDMOUNT_COMMIT are what `--version` prints:
# .git is not in the build context, so without them a build says `0.0.0-dev (commit unknown)`.
# The release workflow uses `prebuilt` with its release binaries, so the images hold the same
# files as the archives.
ARG CARGO_PROFILE=release
ARG MINDMOUNT_VERSION=
ARG MINDMOUNT_COMMIT=unknown

FROM rust:1.99.1-trixie AS build
ARG CARGO_PROFILE
ARG MINDMOUNT_VERSION
ARG MINDMOUNT_COMMIT
WORKDIR /src
COPY . .
# Two cargo commands, not one `cargo build -p A -p B`: one command merges features across both
# packages, which would give the CLI the server's `mindmount-proto` features (`sqlx` among them).
# Crates with the same features compile once, since the target directory is shared.
RUN --mount=type=cache,id=mindmount-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=mindmount-target,target=/src/target,sharing=locked \
    export MINDMOUNT_VERSION MINDMOUNT_COMMIT \
 && cargo build --locked --profile "$CARGO_PROFILE" -p mindmount-server \
 && cargo build --locked --profile "$CARGO_PROFILE" -p mindmount-cli \
 && cp "target/$CARGO_PROFILE/mindmount" "target/$CARGO_PROFILE/mindmount-server" /

FROM scratch AS prebuilt
COPY --from=mindmount-binary --chmod=0755 mindmount /mindmount
COPY --from=mindmount-binary --chmod=0755 mindmount-server /mindmount-server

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

# The mount with the NFS backend on Linux: `mount -t nfs` needs the mount.nfs helper, and
# that helper needs /etc/protocols (netbase) to resolve `tcp`, which the slim image lacks.
FROM mount AS mount-nfs
RUN apt-get update \
 && apt-get install -y --no-install-recommends nfs-common netbase \
 && rm -rf /var/lib/apt/lists/*

FROM debian:trixie-slim AS server
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* \
 && useradd --uid 10001 --user-group --no-create-home mindmount
COPY --from=binary /mindmount-server /usr/local/bin/mindmount-server
# `serve` needs no privileges. The mount stage stays root: FUSE needs SYS_ADMIN.
# Numeric, so a runtime (Kubernetes `runAsNonRoot`) can check it is not root.
USER 10001:10001
EXPOSE 7070
EXPOSE 9464
ENTRYPOINT ["mindmount-server"]
CMD ["serve"]
