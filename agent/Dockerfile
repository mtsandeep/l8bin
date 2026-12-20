FROM rust:slim-trixie AS builder

WORKDIR /build

RUN apt-get update && apt-get install -y pkg-config libssl-dev make && rm -rf /var/lib/apt/lists/*

# Copy workspace manifests for dependency caching
COPY Cargo.toml Cargo.lock ./
COPY litebin-common/Cargo.toml litebin-common/Cargo.toml
COPY agent/Cargo.toml agent/Cargo.toml
COPY orchestrator/Cargo.toml orchestrator/Cargo.toml
COPY cli/Cargo.toml cli/Cargo.toml
COPY compose-bollard/Cargo.toml compose-bollard/Cargo.toml

# Stub all workspace members so cargo can cache deps
RUN mkdir -p litebin-common/src agent/src orchestrator/src cli/src compose-bollard/src \
    && echo "pub fn placeholder() {}" > litebin-common/src/lib.rs \
    && echo "fn main() {}" > agent/src/main.rs \
    && echo "fn main() {}" > orchestrator/src/main.rs \
    && echo "fn main() {}" > cli/src/main.rs \
    && echo "pub fn placeholder() {}" > compose-bollard/src/lib.rs

RUN cargo build --release --bin litebin-agent 2>/dev/null || true

# Copy real sources and build
COPY litebin-common/src litebin-common/src
COPY agent/src agent/src
COPY compose-bollard/src compose-bollard/src

RUN touch litebin-common/src/lib.rs agent/src/main.rs compose-bollard/src/lib.rs \
    && cargo build --release --bin litebin-agent

FROM debian:trixie-slim AS rustic-bin

RUN apt-get update && apt-get install -y ca-certificates curl && rm -rf /var/lib/apt/lists/*
RUN curl -fsSL -o /tmp/rustic.tar.gz \
      https://github.com/rustic-rs/rustic/releases/download/v0.12.0/rustic-v0.12.0-x86_64-unknown-linux-musl.tar.gz \
    && echo "c7dc0772bb6e81f9acdcd7c2642c076c99455b20e3a57b2dfc1b7caee0035184  /tmp/rustic.tar.gz" | sha256sum -c - \
    && tar -xzf /tmp/rustic.tar.gz -C /tmp rustic \
    && chmod 0755 /tmp/rustic

# Keep this digest in sync with DEBIAN_IMAGE in install.sh
FROM debian:trixie-slim@sha256:a72b4433de1cf7d6bae0c4cee74d0547f58601a643b3375f070c51600d63b6b2

RUN apt-get update && apt-get install -y ca-certificates && rm -rf /var/lib/apt/lists/*

COPY --from=builder /build/target/release/litebin-agent /usr/local/bin/litebin-agent
COPY --from=rustic-bin /tmp/rustic /usr/local/bin/rustic

# Keep RSS near live usage: fewer arenas + fast page return (override per host via env)
ENV _RJEM_MALLOC_CONF=dirty_decay_ms:1000,muzzy_decay_ms:0,narenas:2

EXPOSE 8443

CMD ["/usr/local/bin/litebin-agent"]
