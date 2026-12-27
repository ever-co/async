# syntax=docker/dockerfile:1
# Ever Async — single-image deployment: the `everasync` binary + the built
# dashboard. `docker run -p 8100:8100 everasync` is a complete server.

# ── Stage 1: Rust builder ─────────────────────────────────────────────────
# Base pinned to the rust-toolchain.toml channel (1.94 — the floor SeaORM 2 and
# sqlx 0.9 declare). The toolchain file is deliberately NOT copied in: the image
# already ships that toolchain, and copying the file would make rustup
# re-download it plus dev components.
# 🛑 The Debian suffix is EXPLICIT on purpose, and must match the runtime stage.
# `rust:<version>-slim` floats across Debian releases: `1.88-slim` was bookworm,
# `1.94-slim` is trixie. Taking the float silently linked the binary against
# glibc 2.39 while the runtime below is bookworm (2.36), and every container
# died with `GLIBC_2.39 not found` — a crash that only appears at run time, long
# after a green build and a green test suite.
# If you move one of these two images, move both.
FROM rust:1.94-slim-bookworm AS rust-builder

# rusqlite's and sqlx-sqlite's `bundled` SQLite compiles from C source. Both
# resolve to the same libsqlite3-sys, so the two SQLite backends coexist in one
# binary rather than colliding over the native library.
RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/

# --bin everasync builds the server with all default plugin features. `ever-async`
# and `async` are the same program; the runtime stage links them to this one file.
# --locked: build the exact dependency graph in Cargo.lock. Without it cargo may
# silently re-resolve and ship a different set of crates than CI tested, and a
# Cargo.lock that has drifted from Cargo.toml fails here instead of in production.
RUN cargo build --release --locked -p ever-async-cli --bin everasync

# ── Stage 2: Dashboard builder ────────────────────────────────────────────
FROM node:26.12.1-slim AS web-builder

# corepack provisions the pnpm version pinned in package.json#packageManager. Node 25+ no
# longer ships corepack (on node:26 a bare `corepack enable` exits 127), so install it first.
ENV COREPACK_ENABLE_DOWNLOAD_PROMPT=0
RUN npm install -g corepack@0.36.0 && corepack enable

WORKDIR /build
COPY package.json pnpm-lock.yaml pnpm-workspace.yaml turbo.json ./
COPY packages/ packages/

# Build the same reviewed dependency graph used by CI and the docs image.
RUN pnpm install --frozen-lockfile
RUN pnpm --filter @ever-async/dashboard build

# ── Stage 3: Runtime ──────────────────────────────────────────────────────
# Must stay on the same Debian release as the rust-builder above (see the note
# there): the binary is dynamically linked against this image's glibc.
FROM debian:bookworm-slim

# ca-certificates: outbound TLS to Slack/GitHub/Jira/Gauzy/Anthropic/Novu.
# curl: the HEALTHCHECK probe below — debian-slim ships neither curl nor wget, and
# the container must be able to answer "am I healthy?" without an external tool.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system everasync \
    && useradd --system --gid everasync --home-dir /app --shell /usr/sbin/nologin everasync

WORKDIR /app
COPY --from=rust-builder /build/target/release/everasync /usr/local/bin/everasync
# The same program under its other two names (see crates/cli/Cargo.toml).
RUN ln -s everasync /usr/local/bin/ever-async \
    && ln -s everasync /usr/local/bin/async

# Keep the dist path relative to WORKDIR (/app) — the server's static fallback
# resolves DASHBOARD_DIST = "packages/apps/dashboard/dist" against the process
# working directory (crates/server/src/lib.rs). Land it anywhere else and the
# router silently falls back to the "dashboard is not built" stub instead of
# serving the SPA, so this path must stay in lockstep with that constant.
COPY --from=web-builder /build/packages/apps/dashboard/dist packages/apps/dashboard/dist

# /app/data is the mount point for persistent state; point [storage] path at
# /app/data/everasync.db (see docker-compose.yml and docs/self-hosting.md).
RUN mkdir -p /app/data && chown -R everasync:everasync /app

# Unprivileged from here on: the server needs no root capability, and /app —
# including the /app/data volume mount point — is already owned by this user.
USER everasync
EXPOSE 8100

# 8100 is the default `[server] bind` (0.0.0.0:8100, crates/core/src/config.rs).
# /healthz is the cheap liveness route (crates/server/src/lib.rs) — it touches no
# storage and no plugin, so probing it can never wedge the process the way a probe
# on a real route would. start-period covers plugin registry + SQLite open on boot.
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8100/healthz || exit 1

ENTRYPOINT ["everasync"]
CMD ["serve"]
