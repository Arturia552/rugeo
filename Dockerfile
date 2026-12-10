FROM rust:bookworm AS builder

WORKDIR /usr/src/rugeo

# Cache dependency compilation separately from application source changes.
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src \
    && printf 'pub fn _stub() {}\n' > src/lib.rs \
    && printf 'fn main() {}\n' > src/main.rs \
    && cargo build --locked --release --bin rugeo \
    && rm -rf src \
       target/release/rugeo \
       target/release/rugeo.d \
       target/release/librugeo* \
       target/release/deps/rugeo* \
       target/release/deps/librugeo* \
       target/release/.fingerprint/rugeo-*

COPY src ./src
RUN cargo build --locked --release --bin rugeo

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 rugeo \
    && useradd --system --uid 10001 --gid rugeo --home-dir /app --no-create-home --shell /usr/sbin/nologin rugeo \
    && mkdir -p /app/data \
    && chown -R rugeo:rugeo /app/data

WORKDIR /app

COPY --from=builder /usr/src/rugeo/target/release/rugeo /app/rugeo

# Default configuration file mount path; override with RUGEO_CONFIG or --config.
ENV RUGEO_CONFIG=/app/config.toml

EXPOSE 8080

# MMDB data directory matching default mmdb.path = "data/GeoLite2-City.mmdb".
VOLUME ["/app/data"]

USER 10001:10001

ENTRYPOINT ["/app/rugeo"]
