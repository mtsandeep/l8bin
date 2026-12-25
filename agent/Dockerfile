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

ARG CARGO_OPT_LEVEL=3
ARG CARGO_INCREMENTAL=true

# Cache mounts keep cargo incremental across builds; the binary is copied out
# because cache mounts are not part of the stage filesystem.
RUN --mount=type=cache,target=/build/target,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    cargo build --release --bin litebin-agent \
        --config profile.release.opt-level=${CARGO_OPT_LEVEL} \
        --config profile.release.incremental=${CARGO_INCREMENTAL} \
        2>/dev/null || true

# Copy real sources and build
COPY litebin-common/src litebin-common/src
COPY agent/src agent/src
COPY compose-bollard/src compose-bollard/src

RUN --mount=type=cache,target=/build/target,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    touch litebin-common/src/lib.rs agent/src/main.rs compose-bollard/src/lib.rs \
    && cargo build --release --bin litebin-agent \
        --config profile.release.opt-level=${CARGO_OPT_LEVEL} \
        --config profile.release.incremental=${CARGO_INCREMENTAL} \
    && cp /build/target/release/litebin-agent /build/litebin-agent.bin

FROM debian:trixie-slim@sha256:a72b4433de1cf7d6bae0c4cee74d0547f58601a643b3375f070c51600d63b6b2 AS tools

RUN set -eu \
    && apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && arch="$(dpkg --print-architecture)" \
    && case "$arch" in \
         amd64) \
           rustic_url="https://github.com/rustic-rs/rustic/releases/download/v0.12.0/rustic-v0.12.0-x86_64-unknown-linux-musl.tar.gz"; \
           rustic_sha="c7dc0772bb6e81f9acdcd7c2642c076c99455b20e3a57b2dfc1b7caee0035184";; \
         arm64) \
           rustic_url="https://github.com/rustic-rs/rustic/releases/download/v0.12.0/rustic-v0.12.0-aarch64-unknown-linux-musl.tar.gz"; \
           rustic_sha="192d0701216edecba4d523b5ce0e1183b3904140791789ee4974bf70b41b483b";; \
         *) echo "Unsupported architecture: $arch" >&2; exit 1;; \
       esac \
    && curl -fsSL -o /tmp/rustic.tar.gz "$rustic_url" \
    && echo "$rustic_sha  /tmp/rustic.tar.gz" | sha256sum -c - \
    && tar -xzf /tmp/rustic.tar.gz -C /tmp rustic \
    && install -m 0755 /tmp/rustic /usr/local/bin/rustic \
    && rm -rf /tmp/rustic /tmp/rustic.tar.gz

# Runtime stage — keep in sync with Dockerfile.runtime and DEBIAN_IMAGE in install.sh
FROM debian:trixie-slim@sha256:a72b4433de1cf7d6bae0c4cee74d0547f58601a643b3375f070c51600d63b6b2

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /build/litebin-agent.bin /usr/local/bin/litebin-agent
COPY --from=tools /usr/local/bin/rustic /usr/local/bin/rustic

# Keep RSS near live usage: fewer arenas + fast page return (override per host via env)
ENV _RJEM_MALLOC_CONF=dirty_decay_ms:1000,muzzy_decay_ms:0,narenas:2

EXPOSE 8443

CMD ["/usr/local/bin/litebin-agent"]
