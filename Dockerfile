# syntax=docker/dockerfile:1.7
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,id=agent-fs-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=agent-fs-server-target,target=/src/target,sharing=locked \
    cargo build --locked --release -p agent-fs-cli \
 && cp target/release/agent-fs /agent-fs

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /agent-fs /usr/local/bin/agent-fs
EXPOSE 7070
ENTRYPOINT ["agent-fs"]
CMD ["serve"]
