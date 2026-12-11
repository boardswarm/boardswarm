## stage 1: builder
FROM rust:slim-trixie AS builder
ARG DEBIAN_FRONTEND=noninteractive

RUN apt-get update && \
    apt-get install --yes \
      pkg-config \
      protobuf-compiler \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /usr/src/boardswarm

COPY . .

# Optional; the crate version is used when unset or empty
ARG BOARDSWARM_VERSION
RUN cargo build \
      --release \
      --bin boardswarm-cli

## stage 2: runner
FROM debian:trixie-slim
ARG DEBIAN_FRONTEND=noninteractive
ENV RUST_LOG=info

LABEL org.opencontainers.image.title="boardswarm-cli"
LABEL org.opencontainers.image.description="gRPC client for boardswarm used for interacting with development boards"
LABEL org.opencontainers.image.source="https://github.com/boardswarm/boardswarm"

RUN apt-get update && \
    apt-get install --yes \
      ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /usr/src/boardswarm/target/release/boardswarm-cli \
                    /usr/local/bin/boardswarm-cli

VOLUME ["/boardswarm"]
ENTRYPOINT ["/usr/local/bin/boardswarm-cli", "-c", "/boardswarm/config.yaml"]
