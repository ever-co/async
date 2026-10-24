# Ever Async — Docusaurus documentation site (docs-async.ever.co)
#
# Multi-stage: prune the monorepo -> install -> build the static site -> serve
# it from nginx. Mirrors the ever-works / cloc-co/zero docs image pattern
# (.deploy/docker/docs in both).
#
# Build from the REPO ROOT, not from this directory:
#   docker build -f .deploy/docker/docs/Dockerfile -t ever-async-docs .

FROM node:26.12.1-alpine AS base

# Pin pnpm to the version in the root package.json's `packageManager` field so
# the image resolves the lockfile exactly like a developer does. Node 25+ no longer
# ships corepack (on node:26-alpine a bare `corepack enable` exits 127), so install
# it from npm first.
RUN npm install -g corepack@0.36.0 && \
    corepack enable && \
    corepack prepare pnpm@10.33.3 --activate && \
    npm install -g turbo@^2

ENV CI=true

#-- Pruner: isolate the docs workspace and produce a lean build context ------
FROM base AS pruner
WORKDIR /app
COPY . .
RUN turbo prune --scope=@ever-async/docs --docker

#-- Installer + builder ------------------------------------------------------
FROM base AS builder
WORKDIR /app

ENV NODE_ENV=production
ARG EVER_ASYNC_BASE_DOMAIN="ever.co"
ARG EVER_ASYNC_DEPLOY_ENV="prod"
ARG EVER_ASYNC_PUBLIC_SOURCE="false"
ENV EVER_ASYNC_BASE_DOMAIN=$EVER_ASYNC_BASE_DOMAIN
ENV EVER_ASYNC_DEPLOY_ENV=$EVER_ASYNC_DEPLOY_ENV
ENV EVER_ASYNC_PUBLIC_SOURCE=$EVER_ASYNC_PUBLIC_SOURCE

# Dependencies first (lockfile + package.jsons only — better layer cache).
# --prod=false: NODE_ENV=production would otherwise skip devDependencies, but
# the Docusaurus build needs them (tailwindcss/@tailwindcss/postcss, the
# TypeScript config types). Only the static output ships — the runtime stage is
# nginx-only, so nothing from node_modules reaches the final image.
COPY --from=pruner /app/out/json/ .
RUN pnpm install --frozen-lockfile --prod=false

# The rest of the pruned sources.
COPY --from=pruner /app/out/full/ .

# 🛑 REQUIRED. Docusaurus reads its Markdown from `../../../docs/` — the
# repo-root docs folder, which is NOT a workspace package. `turbo prune` only
# follows workspace dependencies, so it does not carry non-workspace path
# references into the pruned output. Without this line the image builds a site
# with zero pages and no error.
COPY docs/ ./docs/

RUN pnpm --filter @ever-async/docs build

#-- Runtime: nginx serving the static build output --------------------------
FROM nginx:1.27-alpine

COPY .deploy/docker/docs/nginx.conf /etc/nginx/conf.d/default.conf

RUN rm -rf /usr/share/nginx/html/*
COPY --from=builder /app/packages/apps/docs/build /usr/share/nginx/html

EXPOSE 80

# nginx:alpine ships an entrypoint that boots nginx in the foreground.
