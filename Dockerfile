# syntax=docker/dockerfile:1

FROM rust:1.88-bookworm AS builder
WORKDIR /src

RUN apt-get update && apt-get install -y --no-install-recommends python3
COPY Cargo.toml Cargo.lock LICENSE LICENSE-COMMERCIAL.md NOTICE ./
COPY LICENSES ./LICENSES
COPY scripts/package-licenses.py ./scripts/
COPY crates ./crates
COPY tests/fixtures/tower-grove.osm.pbf ./tests/fixtures/tower-grove.osm.pbf

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p sidewinder --bin sidewinder \
    && python3 scripts/package-licenses.py /licenses "$(rustc -vV | sed -n 's/^host: //p')" \
    && cp /src/target/release/sidewinder /usr/local/bin/sidewinder \
    && strip /usr/local/bin/sidewinder

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system sidewinder \
    && useradd --system --gid sidewinder --home /data --create-home sidewinder

COPY --from=builder /usr/local/bin/sidewinder /usr/local/bin/sidewinder

COPY --from=builder /licenses/ /usr/local/share/doc/sidewinder/

USER sidewinder
WORKDIR /data
EXPOSE 8780

HEALTHCHECK --interval=15s --timeout=3s --start-period=10s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8780/v1/health >/dev/null || exit 1

ENTRYPOINT ["sidewinder"]
CMD ["serve", "--graph", "/data/region.swmap", "--host", "0.0.0.0", "--port", "8780"]
