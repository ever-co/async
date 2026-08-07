---
sidebar_position: 4
title: Self-hosting
description: Binary, Docker, compose and Kubernetes — plus TLS, the Windows excluded-port-range gotcha, and what to do when SQLite is no longer enough.
---

# Self-hosting

One static binary, one TOML file, embedded SQLite. `everasync serve` is a
complete deployment — no database to provision, no queue, no external service
required.

## Production hostnames

Ever Async runs on four hosts. The dashboard and the API are **the same Rust
binary** — the dashboard is static files served by the same process.

| Role | Today (hyphen form) | Intended end state (dotted form) |
| --- | --- | --- |
| Marketing website | `async.ever.co` | `everasync.com` |
| Dashboard (app) | `app-async.ever.co` | `app.everasync.com` |
| API + webhook ingress | `api-async.ever.co` | `api.everasync.com` |
| Documentation | `docs-async.ever.co` | `docs.everasync.com` |

:::info Why the hyphens
Cloudflare Universal SSL and the zone's ACM packs cover `ever.co` and
`*.ever.co` **only**. A third-level host such as `api.async.ever.co` has no
certificate today and fails TLS. The dotted forms are the intended end state
and are already valid under `everasync.com`, so both are listed wherever hosts
appear.

Keep the base domain in **one** place per project — a constant or an
environment variable — so the switch is a single edit. This documentation site
does exactly that: one `BASE_DOMAIN` constant in `docusaurus.config.ts`.
:::

Slack webhooks go to the API host:

```
https://api-async.ever.co/ingress/slack/events
https://api-async.ever.co/ingress/slack/commands
https://api-async.ever.co/ingress/slack/interactions
```

## Path 1 — build from source

```bash
cargo build --release              # rustup installs the pinned toolchain
./target/release/everasync init    # writes everasync.toml next to the binary
$EDITOR everasync.toml             # enable channels/connectors, set the *_env keys
cp .env.example .env               # fill in secrets, export them into the env
./target/release/everasync serve   # listens on 0.0.0.0:8100
```

### Trimming the binary

Every plugin ships in the default build; a section absent from the config
leaves its plugin unregistered, so compiling one in costs nothing at runtime.
For a purpose-built image, trim the feature list:

```bash
# Slack + GitHub + OpenRouter only
cargo build --release -p ever-async-cli \
  --no-default-features --features slack,github,openrouter
```

Available features: `slack`, `discord`, `github`, `jira`, `gauzy`,
`anthropic`, `openai`, `openrouter`, `gemini`, `grok`, `ollama`, `compat`,
`novu`, `auth-token`, `auth-local`.

A config that names a provider whose feature was compiled out fails at startup
with a message listing what the binary *does* support — never silently. The two
auth features additionally back the `everasync auth` subcommands: `auth token`
needs `auth-token`, `auth hash` needs `auth-local`, and each says so by name if
you trimmed it out. See [Security & authentication](./security.md).

### The dashboard

Optional when building from source. To serve it, build it once and keep
`packages/apps/dashboard/dist` relative to the server's working directory —
that is exactly where the static fallback looks:

```bash
pnpm install && pnpm --filter @ever-async/dashboard build
```

Without it, non-API routes answer with a pointer to the build instructions
rather than a bare 404.

:::warning Windows: `os error 10013` on bind
If `serve` fails to bind, the port sits inside a Hyper-V/WinNAT **excluded port
range** — commonly 8080–8579, which includes the default **8100**. Windows
reserves those ranges for NAT and refuses the bind with a permissions error
rather than "address in use", which is why it looks like a firewall problem.

```powershell
netsh interface ipv4 show excludedportrange protocol=tcp
```

Pick a `[server] bind` port outside every listed range.
:::

## Path 2 — Docker

The repo `Dockerfile` builds the binary and the dashboard into one image
(binary plus `packages/apps/dashboard/dist` under `/app`, non-root user, port
8100):

```bash
docker build -t everasync .

docker run -d --name everasync \
  -p 8100:8100 \
  --env-file .env \
  -v "$PWD/everasync.toml:/app/everasync.toml:ro" \
  -v "$PWD/data:/app/data" \
  everasync
```

Point `[storage] path` at the mounted volume so the database survives container
replacement:

```toml
[storage]
path = "/app/data/everasync.db"
```

The config is mounted **read-only** and holds no secrets — those arrive through
`--env-file`. That separation is the whole reason for the
[`*_env` rule](./configuration.md#the-_env-secret-indirection-rule).

## Path 3 — docker compose

```bash
cp .env.example .env    # fill in secrets
everasync init          # or write everasync.toml by hand
docker compose up -d
```

`docker-compose.yml` is a single service: `build: .`, `8100:8100`,
`env_file: .env`, `./data` mounted at `/app/data` for the SQLite file, and
`everasync.toml` mounted read-only.

## Path 4 — Kubernetes

Nothing special is required — one Deployment, one Service, one Ingress. Four
things to get right:

**1. State.** SQLite is a file. Use a `PersistentVolumeClaim` and **one
replica**:

```yaml
spec:
  replicas: 1                    # see "Scaling later" below
  strategy:
    type: Recreate               # never two pods on one RWO volume
```

**2. Config and secrets, separately.** The TOML in a `ConfigMap`, the values in
a `Secret` — the `*_env` rule maps onto Kubernetes exactly:

```yaml
volumeMounts:
  - name: config
    mountPath: /app/everasync.toml
    subPath: everasync.toml
    readOnly: true
envFrom:
  - secretRef:
      name: everasync-secrets     # SLACK_BOT_TOKEN, GITHUB_TOKEN, EVERASYNC_API_TOKENS, …
```

**3. Probes.** `/healthz` returns `ok` and touches nothing expensive:

```yaml
livenessProbe:
  httpGet: { path: /healthz, port: 8100 }
readinessProbe:
  httpGet: { path: /healthz, port: 8100 }
```

Never point a probe at `/api/v1/...` or `/` — a probe that does real work turns
a slow dependency into a restart loop.

Scrape [`/metrics`](./operations.md) with a `ServiceMonitor` or a
`prometheus.io/scrape` annotation.

**4. Authentication, if the Ingress is reachable from outside the cluster.**
An `Ingress` object is usually a public hostname, and the API is writable, so
this is the deployment path where the default matters most:

```toml
[auth]
mode = "authenticated"
provider = "token"

[auth.providers.token]
tokens_env = "EVERASYNC_API_TOKENS"
```

`EVERASYNC_API_TOKENS` goes in the same `Secret` as everything else — the
`*_env` rule is unchanged. Mint the values with `everasync auth token`. The
`token` provider is stateless, unlike the `local` provider's in-memory
sessions, so it is also the one that survives a pod restart cleanly.

Leave `/ingress/*` and `/healthz` out of any `nginx.ingress.kubernetes.io/auth-*`
annotation you add at the Ingress: Slack cannot satisfy a basic-auth challenge
and a probe that gets a 401 restarts the pod. Full treatment in
**[Security & authentication](./security.md)**.

## Reverse proxy / TLS

**Slack only delivers webhooks over HTTPS**, and Ever Async serves plain HTTP
on `:8100`. Terminate TLS in front of it — Caddy (`reverse_proxy localhost:8100`,
automatic certificates), nginx + certbot, Traefik, or a Cloudflare Tunnel
pointed at `http://localhost:8100`.

:::danger Forward the body unmodified
Signature verification is computed over the **raw request body**. A proxy that
re-encodes, pretty-prints, re-chunks or otherwise rewrites the body invalidates
every signature and every webhook fails with `Verification` errors — which look
exactly like a wrong signing secret. This is the single most common deployment
failure.

Also make sure the host clock is right: the timestamp check that guards against
replay attacks rejects requests that look stale, and clock skew reads as skew.
:::

Two more:

- **Only `/ingress/*` needs to be reachable from the internet.** Slack must
  reach it; nothing else must. (Ever Async's own auth allowlist is four
  prefixes — `/ingress`, `/healthz`, and the two `/api/v1/auth/{mode,login}`
  routes the dashboard needs before it holds a credential — but that is the
  *app's* gate, not a reason to publish them.)
- **`/api/v1` is a writable API, and authentication is off by default.**
  `PUT /api/v1/charter` rewrites the rules every nudge cites, `PUT
  /api/v1/policies/…` can silence the bot in a channel, and `POST
  /api/v1/digest/send` sends real messages to real people. `/metrics` is not
  public either. Ingress is different — it is protected by each platform's
  request signature, which is why it stays anonymous.

:::danger Do not put this on a public hostname unconfigured
On a private network the default (`[auth] mode = "local_trusted"`, no
credential required) is correct and deliberate. Reachable from the internet it
means anyone who knows the hostname can turn your bot off.

Turn on the optional [`[auth]` block](./configuration.md#auth--optional) — one
config change with the `token` provider — and read
**[Security & authentication](./security.md)** for the threat model, the
role-to-endpoint table, and a lockdown checklist if you are exposed right now.
:::

## Backups

Everything that matters is the SQLite file at `[storage] path`: events,
policies, the stored charter, pending nudges and context records. Copy it on a
schedule.

Use the SQLite backup API rather than `cp` on a live file:

```bash
sqlite3 /app/data/everasync.db ".backup '/backup/everasync-$(date +%F).db'"
```

Losing it is not catastrophic — Ever Async re-learns from traffic — but you
lose per-conversation policies and the charter, so a restore is cheaper than a
re-setup.

## Scaling later

SQLite is a deliberate MVP choice: *"easy to run" beats scale we do not have
yet.* When a deployment outgrows it, the `Storage` trait is the exit — a
Postgres implementation slots in behind the same schema (events, seen events,
policies, settings, pending nudges, nudges, contexts) without touching the
pipeline or any plugin.

Before running more than one replica, two things must change:

1. **Storage.** SQLite on a shared volume is not a multi-writer database.
2. **The nudge scheduler.** It is an in-process `tokio` delay map. Two replicas
   would each arm their own timer for the same message and **double-nudge** the
   author — the worst failure this product has. Pending nudges are persisted
   and restorable, but the timers themselves are per-process.

Until both are addressed: **one instance, one SQLite file, regular copies of
`/app/data`.**
