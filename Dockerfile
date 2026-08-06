# syntax=docker/dockerfile:1
# Ever Async — single-image deployment: the `everasync` binary + the built
# dashboard. `docker run -p 8100:8100 everasync` is a complete server.

# ── Stage 1: Rust builder ─────────────────────────────────────────────────
# Base pinned to the rust-toolchain.toml channel (1.88). The toolchain file
# is deliberately NOT copied in: the image already ships that toolchain, and
# copying the file would make rustup re-download it plus dev components.
FROM rust:1.88-slim AS rust-builder

# rusqlite's `bundled` feature compiles SQLite from C source.
RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/

# -p ever-async-cli builds the `everasync` bin with all default plugin features.
RUN cargo build --release -p ever-async-cli

# ── Stage 2: Dashboard builder ────────────────────────────────────────────
FROM node:22-slim AS web-builder

# corepack provisions the pnpm version pinned in package.json#packageManager.
ENV COREPACK_ENABLE_DOWNLOAD_PROMPT=0
RUN corepack enable

WORKDIR /build
COPY package.json pnpm-workspace.yaml turbo.json ./
COPY packages/ packages/

# Switch to `COPY pnpm-lock.yaml ./` + --frozen-lockfile once the lockfile
# stabilizes.
RUN pnpm install --no-frozen-lockfile
RUN pnpm --filter @ever-async/dashboard build

# ── Stage 3: Runtime ──────────────────────────────────────────────────────
FROM debian:bookworm-slim

# ca-certificates: outbound TLS to Slack/GitHub/Jira/Gauzy/Anthropic/Novu.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system everasync \
    && useradd --system --gid everasync --home-dir /app --shell /usr/sbin/nologin everasync

WORKDIR /app
COPY --from=rust-builder /build/target/release/everasync /usr/local/bin/everasync

# Keep the dist path relative to WORKDIR — the server's static fallback
# serves packages/apps/dashboard/dist from the working directory.
COPY --from=web-builder /build/packages/apps/dashboard/dist packages/apps/dashboard/dist

# /app/data is the mount point for persistent state; point [storage] path at
# /app/data/everasync.db (see docker-compose.yml and docs/self-hosting.md).
RUN mkdir -p /app/data && chown -R everasync:everasync /app

USER everasync
EXPOSE 8100
ENTRYPOINT ["everasync"]
CMD ["serve"]
