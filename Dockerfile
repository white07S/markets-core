# One image for every program: `markets-migrate`, `markets-collect`, `markets-api` (the
# default), `markets-engine`, `markets-fundamentals` or `markets-archive`, chosen by the container's command. compose.yaml
# runs all but the archive, which a timer runs (`docker compose run --rm api markets-archive`).
#
# The layout inside mirrors a checkout (/app/python, /app/sql, /app/web/dist), so the programs
# find the schema and the built explorer where they look for them in a checkout.
# Base images are pinned by digest; a bump changes the tag and the digest together.

# 1. The explorer, built once.
FROM node:24.24.0-trixie-slim@sha256:dba4ec110a0d6a2f5c030319586a231e634325e344b80577e25f9cbf303aa6f7 AS web
WORKDIR /app/web
COPY web/package.json web/package-lock.json ./
RUN npm ci --no-audit --no-fund
COPY web/ ./
RUN npm run build

# 2. The Rust programs (`markets-engine`, `markets-fundamentals`), from the lock file, with the toolchain
#    rust/rust-toolchain.toml names (RUSTUP_TOOLCHAIN: the image's own, no components to fetch).
FROM rust:1.97.1-trixie@sha256:b1b3c9c0d921d7fa0a6d1f9ec7e4eab87f8c8ec97644c3d791450f131dec813f AS rust
ENV RUSTUP_TOOLCHAIN=1.97.1 CARGO_TERM_COLOR=never
WORKDIR /app/rust
COPY rust/ ./
# market-store embeds the reference-data schema, which it applies with its migrations.
COPY sql/reference_data.sql /app/sql/reference_data.sql
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/app/rust/target,sharing=locked \
    cargo build --locked --release -p market-service --bin markets-engine -p market-fundamentals --bin markets-fundamentals \
    && install -m 0755 target/release/markets-engine target/release/markets-fundamentals /usr/local/bin/

# 3. The Python environment, from the lock file; uv stays in this stage.
FROM ghcr.io/astral-sh/uv:0.14.0@sha256:63f073253f2826c7776cfd6072c08003422c4ada0ed87c7edc734ad2358f2c7f AS uv
FROM python:3.13.18-slim-trixie@sha256:168d3a5d10f2152f8e8d77b6843ac82c22a846cfefeef7afdf9aa630404e82a7 AS python
COPY --from=uv /uv /usr/local/bin/uv
ENV UV_COMPILE_BYTECODE=1 UV_LINK_MODE=copy UV_PYTHON_DOWNLOADS=never UV_PYTHON=/usr/local/bin/python3
WORKDIR /app/python
# The dependencies first, so that a change to the code alone reuses this layer.
COPY python/pyproject.toml python/uv.lock python/README.md ./
RUN uv sync --locked --no-dev --no-install-project
COPY python/src ./src
RUN uv sync --locked --no-dev

# 4. The runtime: Python, the environment, the engine, the schema and the explorer; no build
#    tools.
FROM python:3.13.18-slim-trixie@sha256:168d3a5d10f2152f8e8d77b6843ac82c22a846cfefeef7afdf9aa630404e82a7
ARG VERSION=dev
LABEL org.opencontainers.image.title="markets-core" \
      org.opencontainers.image.description="Collector, engine, HTTP API and explorer for delayed market data files" \
      org.opencontainers.image.source="https://github.com/white07S/markets-core" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.version="${VERSION}"
RUN groupadd --system --gid 10001 markets \
    && useradd --system --uid 10001 --gid markets --create-home --home-dir /home/markets \
        --shell /usr/sbin/nologin markets \
    && mkdir -p /srv/markets/originals /srv/markets/archive-work \
    && chown markets:markets /srv/markets/originals /srv/markets/archive-work
COPY --from=python /app/python /app/python
COPY --from=rust /usr/local/bin/markets-engine /usr/local/bin/markets-fundamentals /usr/local/bin/
COPY sql /app/sql
COPY --from=web /app/web/dist /app/web/dist
# The configuration is mounted at /srv/markets/markets.toml; originals.dir's default
# ("originals", beside it) is /srv/markets/originals, a volume in compose.yaml.
ENV PATH=/app/python/.venv/bin:$PATH \
    PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1 \
    MARKETS_CONFIG=/srv/markets/markets.toml
WORKDIR /srv/markets
USER markets
# DuckDB's extensions for markets-archive, in the user's home: a run never downloads them.
RUN markets-archive --install-extensions
EXPOSE 8000
CMD ["markets-api"]
