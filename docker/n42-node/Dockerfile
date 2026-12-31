# N42 Node — Multi-stage Docker build
#
# Build context must include both n42-26/ and reth/ directories.
# Usage: docker build -t n42-node -f docker/n42-node/Dockerfile ../../..

# ── Build stage ──
FROM rust:1.101.0-bookworm AS builder

WORKDIR /build

# Install build dependencies
RUN apt-get update && apt-get install -y cmake clang libclang-dev pkg-config libssl-dev git python3 \
    && rm -rf /var/lib/apt/lists/*

# Copy reth and apply the same cache API patch used by CI.
COPY reth/ /build/reth/
COPY n42-26/patches/ /build/n42-26/patches/
# The script compares its patch list with the lock.
COPY n42-26/reth-source.lock /build/n42-26/reth-source.lock
COPY n42-26/scripts/apply-reth-patches.sh /build/n42-26/scripts/apply-reth-patches.sh
RUN bash /build/n42-26/scripts/apply-reth-patches.sh /build/reth

# Copy n42 workspace
COPY n42-26/Cargo.toml n42-26/Cargo.lock /build/n42-26/
COPY n42-26/crates/ /build/n42-26/crates/
COPY n42-26/bin/ /build/n42-26/bin/
COPY n42-26/tests/e2e/ /build/n42-26/tests/e2e/
# Vendored dependency repairs the workspace [patch]es in (evm2 itself among them).
COPY n42-26/vendor/ /build/n42-26/vendor/

WORKDIR /build/n42-26

# Build release binary
RUN cargo build --release --locked -p n42-node-bin \
    && strip /build/n42-26/target/release/n42-node

# ── Runtime stage ──
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

# Create non-root user
RUN useradd -m -s /bin/bash n42

# Copy binary from builder
COPY --from=builder /build/n42-26/target/release/n42-node /usr/local/bin/n42-node

# Create data directory
RUN mkdir -p /data/n42 && chown n42:n42 /data/n42

USER n42
WORKDIR /data/n42

ENV N42_VALIDATOR_COUNT="1"
ENV N42_DATA_DIR="/data/n42"
ENV N42_CONSENSUS_PORT="9400"
ENV N42_STARHUB_PORT="9443"
ENV N42_TRUSTED_PEERS=""
ENV N42_ENABLE_MDNS="false"
ENV N42_ENABLE_DHT="false"

EXPOSE 8545 8546 9400/udp 9443/udp 9001

HEALTHCHECK --interval=30s --timeout=5s --retries=3 \
    CMD curl -sf http://localhost:8545/ -X POST \
        -H "Content-Type: application/json" \
        -d '{"jsonrpc":"2.0","method":"n42_health","params":[],"id":1}' \
        | grep -q '"status":"ok"' || exit 1

ENTRYPOINT ["n42-node", "node"]
CMD ["--http", "--http.addr", "0.0.0.0", "--metrics", "0.0.0.0:9001"]
