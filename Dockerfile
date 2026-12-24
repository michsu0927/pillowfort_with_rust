# syntax=docker/dockerfile:1

# ---- build Rust ----
FROM rust:bookworm AS builder
WORKDIR /build

# Cache dependencies first: copy manifests, build a dummy, then real sources.
COPY Cargo.toml Cargo.lock* ./
COPY crates/slot-core/Cargo.toml crates/slot-core/Cargo.toml
COPY crates/slot-server/Cargo.toml crates/slot-server/Cargo.toml
RUN mkdir -p crates/slot-core/src crates/slot-server/src \
    && echo 'fn main() {}' > crates/slot-server/src/main.rs \
    && echo '' > crates/slot-core/src/lib.rs \
    && cargo build --release -p slot-server 2>/dev/null || true

COPY crates ./crates
# Touch sources so cargo rebuilds the real code, not the dummy.
RUN find crates -name '*.rs' -exec touch {} + \
    && cargo build --release -p slot-server \
    && cp target/release/slot-server /slot-server

# ---- runtime ----
FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl sqlite3 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --home /app --shell /usr/sbin/nologin app \
    && mkdir -p /app/web /data \
    && chown -R app:app /app /data
WORKDIR /app
COPY --from=builder /slot-server /app/slot-server
COPY web ./web
COPY LICENSES.txt ./LICENSES.txt
USER app

ENV BIND=0.0.0.0:8080 \
    ADMIN_BIND=0.0.0.0:9093 \
    DATABASE_URL=sqlite:///data/game.db?mode=rwc \
    WEB_DIR=/app/web \
    RUST_LOG=slot_server=info

# 8080: public game. 9093: admin — compose must publish it on host loopback
# only (127.0.0.1:9093:9093); never expose it on a public interface.
EXPOSE 8080 9093
VOLUME ["/data"]
HEALTHCHECK --interval=15s --timeout=3s --retries=5 \
    CMD curl -fsS http://127.0.0.1:8080/healthz || exit 1
ENTRYPOINT ["/app/slot-server"]
