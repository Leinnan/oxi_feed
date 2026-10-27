set dotenv-load := true

# Standalone Tailwind CLI (no Node): put `tailwindcss` on PATH or in .tools/.
tailwind := if path_exists(".tools/tailwindcss") == "true" { ".tools/tailwindcss" } else { "tailwindcss" }

default:
    @just --list

fmt:
    cargo fmt --all

fmt-check:
    cargo fmt --all -- --check

check:
    cargo check --locked --workspace --all-targets

test:
    cargo test --locked --workspace

clippy:
    cargo clippy --locked --workspace --all-targets -- -D warnings

# Real rustdoc check: fails on broken links and incomplete public docs.
docs-check:
    RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps

# Regenerate the trimmed stylesheet from styles/input.css and the templates.
css:
    {{tailwind}} -i styles/input.css -o src/static/app.css --minify

# Maskable and Apple icons come from the full-bleed icons/icon.svg.
# Regenerate the PWA icons (needs `rsvg-convert`).
icons:
    rsvg-convert -w 192 -h 192 src/static/favicon.svg -o src/static/icons/icon-192.png
    rsvg-convert -w 512 -h 512 src/static/favicon.svg -o src/static/icons/icon-512.png
    rsvg-convert -w 512 -h 512 src/static/icons/icon.svg -o src/static/icons/maskable-512.png
    rsvg-convert -w 180 -h 180 src/static/icons/icon.svg -o src/static/icons/apple-touch-icon.png

# Fails when src/static/app.css is stale relative to the templates.
css-check:
    #!/usr/bin/env sh
    set -eu
    tmp="$(mktemp)"
    trap 'rm -f "$tmp"' EXIT
    {{tailwind}} -i styles/input.css -o "$tmp" --minify
    cmp -s "$tmp" src/static/app.css || { echo "src/static/app.css is stale: run 'just css'"; exit 1; }

run:
    OXI_FEED_LISTEN_ADDR="${OXI_FEED_DEV_LISTEN_ADDR:-127.0.0.1:8080}" OXI_FEED_DATABASE_URL="${OXI_FEED_DEV_DATABASE_URL:-sqlite://data/oxi_feed.db?mode=rwc}" OXI_FEED_STATIC_DIR=src/static OXI_FEED_TEMPLATE_DIR=src/templates cargo run --locked --package oxi_feed

build:
    cargo build --locked --profile dist --package oxi_feed

# Large dataset for performance work (see crates/oxi_feed-seed): a fresh
# data/seed.db, then serve it with `just seed-serve`. Users user1..user3,
# password `seed-password`.
seed *args:
    rm -f data/seed.db data/seed.db-wal data/seed.db-shm
    cargo run --release --locked --package oxi_feed-seed -- --database "sqlite://data/seed.db?mode=rwc" {{args}}

seed-serve:
    OXI_FEED_LISTEN_ADDR=127.0.0.1:3100 OXI_FEED_DATABASE_URL=sqlite://data/seed.db OXI_FEED_STATIC_DIR=src/static OXI_FEED_TEMPLATE_DIR=src/templates cargo run --release --locked --package oxi_feed

# Benchmarks (crates/oxi_feed-bench, docs/PERFORMANCE.md). Criterion
# reports land in target/criterion; `bench-save`/`bench-compare` keep and
# compare named baselines.
bench *args:
    cargo bench --locked --package oxi_feed-bench -- {{args}}

bench-save name:
    cargo bench --locked --package oxi_feed-bench -- --save-baseline {{name}}

bench-compare name:
    cargo bench --locked --package oxi_feed-bench -- --baseline {{name}}

# Mixed HTTP load over the seeded dataset at several concurrencies.
bench-load *args:
    cargo run --release --locked --package oxi_feed-bench -- load {{args}}

# Heap allocations of fixed scenarios (dhat).
bench-alloc:
    cargo run --release --locked --package oxi_feed-bench --features dhat -- alloc

# CPU profile of the load test (samply opens the Firefox profiler).
profile *args:
    cargo build --release --locked --package oxi_feed-bench
    samply record target/release/oxi_feed-bench load {{args}}

verify: fmt-check check test clippy docs-check css-check

docker-build:
    docker compose build

docker-up:
    docker compose up --build -d

docker-down:
    docker compose down

logs:
    docker compose logs --follow app

# Deploy over SSH: pull and rebuild on the server.
deploy server path="/opt/oxi_feed":
    ssh {{server}} 'cd {{path}} && git pull --ff-only && docker compose up -d --build'

# Cold backup: stop writes and archive the complete persistent volume.
backup:
    #!/usr/bin/env sh
    set -eu
    mkdir -p backups
    archive="backups/oxi_feed-$(date -u +%Y%m%dT%H%M%SZ).tar.gz"
    docker compose stop app
    trap 'docker compose start app >/dev/null' EXIT HUP INT TERM
    docker compose run --rm --no-deps --entrypoint sh app -c \
      'tar -C /data -czf - .' > "$archive"
    docker compose start app >/dev/null
    trap - EXIT HUP INT TERM
    printf '%s\n' "$archive"

# Destructive restore of the complete persistent volume from a cold backup.
restore archive:
    #!/usr/bin/env sh
    set -eu
    test -f "{{archive}}"
    docker compose down
    docker compose run --rm --no-deps --entrypoint sh app -c \
      'rm -rf /data/* /data/.[!.]* /data/..?*; tar -C /data -xzf -' < "{{archive}}"
    docker compose up -d
