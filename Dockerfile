# syntax=docker/dockerfile:1.7
FROM rust:1-bookworm AS builder

WORKDIR /app

# Copy the complete workspace so Cargo can resolve every local path dependency.
# BuildKit cache mounts keep repeated builds reasonably fast.
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/app/target \
    cargo build --locked --profile dist --package oxi_feed && \
    install -Dm0755 target/dist/oxi_feed /out/oxi_feed

FROM debian:bookworm-slim AS runtime

RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates curl && \
    rm -rf /var/lib/apt/lists/* && \
    groupadd --gid 10001 oxi_feed && \
    useradd --uid 10001 --gid 10001 --no-create-home --home-dir /app \
      --shell /usr/sbin/nologin oxi_feed && \
    mkdir -p /app /data && \
    chown -R 10001:10001 /app /data

WORKDIR /app
# Templates and static assets are embedded in the binary, so the runtime
# image needs nothing but the executable itself.
COPY --from=builder --chown=10001:10001 /out/oxi_feed /usr/local/bin/oxi_feed

# glibc creates up to 8 malloc arenas per core for a threaded process and
# rarely returns their memory; two keep the resident size close to the
# live heap.
ENV MALLOC_ARENA_MAX=2 \
    OXI_FEED_LISTEN_ADDR=0.0.0.0:8080 \
    OXI_FEED_DATABASE_URL=sqlite:///data/oxi_feed.db?mode=rwc \
    OXI_FEED_COOKIE_SECURE=false \
    RUST_LOG=oxi_feed=info

USER 10001:10001
EXPOSE 8080
VOLUME ["/data"]

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl --fail --silent --show-error http://127.0.0.1:8080/ready >/dev/null || exit 1

ENTRYPOINT ["/usr/local/bin/oxi_feed"]
