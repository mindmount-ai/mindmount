FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release -p agent-fs-cli

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/agent-fs /usr/local/bin/agent-fs
EXPOSE 7070
ENTRYPOINT ["agent-fs"]
CMD ["serve"]
