# syntax=docker/dockerfile:1.7
# Build context: apps/agent-fs. The Rust build runs here, never on the host.
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,id=agent-fs-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=agent-fs-mount-target,target=/src/target,sharing=locked \
    cargo build --locked --release -p agent-fs-cli --features mount \
 && cp target/release/agent-fs /agent-fs

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates fuse3 \
 && rm -rf /var/lib/apt/lists/* \
 && echo user_allow_other >> /etc/fuse.conf
COPY --from=build /agent-fs /usr/local/bin/agent-fs
ENTRYPOINT ["agent-fs"]
CMD ["mount", "/shared/fs"]
