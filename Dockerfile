# syntax=docker/dockerfile:1

FROM rust:1.88-bookworm AS builder
WORKDIR /src

# Cache dependency compilation separately from workspace sources when manifests don't change.
COPY Cargo.toml Cargo.lock ./
COPY crates/osm/Cargo.toml crates/osm/Cargo.toml
COPY crates/core/Cargo.toml crates/core/Cargo.toml
COPY crates/build/Cargo.toml crates/build/Cargo.toml
COPY crates/transit/Cargo.toml crates/transit/Cargo.toml
COPY crates/server/Cargo.toml crates/server/Cargo.toml
COPY crates/cli/Cargo.toml crates/cli/Cargo.toml
COPY crates ./crates

RUN cargo build --release --locked -p sidewinder --bin sidewinder \
    && strip target/release/sidewinder

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system sidewinder \
    && useradd --system --gid sidewinder --home /data --create-home sidewinder

COPY --from=builder /src/target/release/sidewinder /usr/local/bin/sidewinder

USER sidewinder
WORKDIR /data
EXPOSE 8780

HEALTHCHECK --interval=15s --timeout=3s --start-period=10s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8780/v1/health >/dev/null || exit 1

ENTRYPOINT ["sidewinder"]
CMD ["serve", "--graph", "/data/region.swmap", "--host", "0.0.0.0", "--port", "8780"]
