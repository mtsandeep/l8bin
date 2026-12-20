FROM rust:slim-trixie AS builder

WORKDIR /build

RUN apt-get update && apt-get install -y pkg-config libssl-dev make && rm -rf /var/lib/apt/lists/*

# Copy workspace manifests for dependency caching
COPY Cargo.toml Cargo.lock ./
COPY litebin-common/Cargo.toml litebin-common/Cargo.toml
COPY orchestrator/Cargo.toml orchestrator/Cargo.toml
COPY agent/Cargo.toml agent/Cargo.toml
COPY cli/Cargo.toml cli/Cargo.toml
COPY compose-bollard/Cargo.toml compose-bollard/Cargo.toml

# Stub sources so cargo can cache deps
RUN mkdir -p litebin-common/src orchestrator/src agent/src cli/src compose-bollard/src \
    && echo "pub fn placeholder() {}" > litebin-common/src/lib.rs \
    && echo "fn main() {}" > orchestrator/src/main.rs \
    && echo "fn main() {}" > agent/src/main.rs \
    && echo "fn main() {}" > cli/src/main.rs \
    && echo "pub fn placeholder() {}" > compose-bollard/src/lib.rs

RUN cargo build --release -p litebin-orchestrator 2>/dev/null || true

# Copy real sources and build
COPY litebin-common/src litebin-common/src
COPY orchestrator/src orchestrator/src
COPY compose-bollard/src compose-bollard/src
COPY docs/llms.txt docs/llms.txt

RUN touch litebin-common/src/lib.rs orchestrator/src/main.rs compose-bollard/src/lib.rs \
    && cargo build --release -p litebin-orchestrator

FROM debian:trixie-slim AS rustic-bin

RUN apt-get update && apt-get install -y ca-certificates curl && rm -rf /var/lib/apt/lists/*
RUN curl -fsSL -o /tmp/rustic.tar.gz \
      https://github.com/rustic-rs/rustic/releases/download/v0.12.0/rustic-v0.12.0-x86_64-unknown-linux-musl.tar.gz \
    && echo "c7dc0772bb6e81f9acdcd7c2642c076c99455b20e3a57b2dfc1b7caee0035184  /tmp/rustic.tar.gz" | sha256sum -c - \
    && tar -xzf /tmp/rustic.tar.gz -C /tmp rustic \
    && chmod 0755 /tmp/rustic

# Runtime stage — keep this digest in sync with DEBIAN_IMAGE in install.sh
FROM debian:trixie-slim@sha256:a72b4433de1cf7d6bae0c4cee74d0547f58601a643b3375f070c51600d63b6b2

RUN apt-get update && apt-get install -y ca-certificates curl && rm -rf /var/lib/apt/lists/* \
    && curl -fsSL -o /tmp/age.tar.gz \
      https://github.com/FiloSottile/age/releases/download/v1.4.0/age-v1.4.0-linux-amd64.tar.gz \
    && echo "63d2f666efd5456eff86c956449ecb322f2b6eb6c5a5af4714ebb318650867cd  /tmp/age.tar.gz" | sha256sum -c - \
    && tar -xzf /tmp/age.tar.gz -C /tmp age/age age/age-keygen \
    && install -m 0755 /tmp/age/age /usr/local/bin/age \
    && install -m 0755 /tmp/age/age-keygen /usr/local/bin/age-keygen \
    && rm -rf /tmp/age /tmp/age.tar.gz

WORKDIR /app
COPY --from=builder /build/target/release/litebin-orchestrator /app/litebin-orchestrator
COPY --from=rustic-bin /tmp/rustic /usr/local/bin/rustic

RUN mkdir -p /app/data

# Keep RSS near live usage: fewer arenas + fast page return (override per host via env)
ENV _RJEM_MALLOC_CONF=dirty_decay_ms:1000,muzzy_decay_ms:0,narenas:2

EXPOSE 5080

CMD ["/app/litebin-orchestrator"]
