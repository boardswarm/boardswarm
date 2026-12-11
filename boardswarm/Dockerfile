## stage 1: builder
FROM rust:slim-trixie AS builder
ARG DEBIAN_FRONTEND=noninteractive

RUN apt-get update && \
    apt-get install --yes \
      pkg-config \
      protobuf-compiler \
      libudev-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /usr/src/boardswarm

COPY . .

# Optional; the crate version is used when unset or empty
ARG BOARDSWARM_VERSION
RUN cargo build \
      --release \
      --bin boardswarm

## stage 2: runner
FROM debian:trixie-slim
ARG DEBIAN_FRONTEND=noninteractive
ENV RUST_LOG=info

EXPOSE 6683

LABEL org.opencontainers.image.title="boardswarm"
LABEL org.opencontainers.image.description="gRPC server exposing APIs useful for interacting with development boards"
LABEL org.opencontainers.image.source="https://github.com/boardswarm/boardswarm"

RUN apt update && \
    apt install --yes \
      ca-certificates \
      libudev1 \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /usr/src/boardswarm/target/release/boardswarm \
                    /usr/local/bin/boardswarm

ENTRYPOINT ["/usr/local/bin/boardswarm", "/etc/boardswarm/server.conf"]
