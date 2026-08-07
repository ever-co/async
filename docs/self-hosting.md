# Self-hosting Ever Async

One static binary, one TOML file, embedded SQLite. `everasync serve` is a
complete deployment — no external services required. Three ways to run it:

## Path 1 — build from source

```bash
cargo build --release              # rustup auto-installs the pinned 1.88
./target/release/everasync init    # writes everasync.toml next to the binary
$EDITOR everasync.toml             # enable channels/connectors, set *_env keys
cp .env.example .env               # fill in secrets, export them into the env
./target/release/everasync serve   # listens on 0.0.0.0:8100
```

The dashboard is optional when building from source; to serve it, build it
once (`pnpm install && pnpm --filter @ever-async/dashboard build`) and keep
`packages/apps/dashboard/dist` relative to the server's working directory —
that is where the static fallback looks.

> **Windows note:** if `serve` fails with `os error 10013` on bind, the port
> sits inside a Hyper-V/WinNAT *excluded port range* (commonly 8080–8579 —
> which can include the default 8100). List the reserved ranges with
> `netsh interface ipv4 show excludedportrange protocol=tcp` and pick a
> `[server] bind` port outside them.

## Path 2 — Docker

The [`Dockerfile`](../Dockerfile) builds the binary and the dashboard into one
image (binary + `packages/apps/dashboard/dist` under `/app`, non-root user,
port 8100):

```bash
docker build -t everasync .
docker run -d --name everasync \
  -p 8100:8100 \
  --env-file .env \
  -v "$PWD/everasync.toml:/app/everasync.toml:ro" \
  -v "$PWD/data:/app/data" \
  everasync
```

Point `[storage] path` at the mounted volume — `/app/data/everasync.db` — so
the database survives container replacement.

## Path 3 — docker compose

```bash
cp .env.example .env    # fill in secrets
everasync init          # or write everasync.toml by hand (reference below)
docker compose up -d
```

[`docker-compose.yml`](../docker-compose.yml) is a single service: `build: .`,
`8100:8100`, `env_file: .env`, `./data` mounted at `/app/data` for the SQLite
file, and `everasync.toml` mounted read-only.

## `everasync.toml` reference

Secrets are **never** stored in the file. Every credential key is a `*_env`
indirection: the config stores the *name* of an environment variable
(`bot_token_env = "SLACK_BOT_TOKEN"`), and only the environment holds the
value. Plugin sections (`[channels.*]`, `[connectors.*]`, `[llm]`,
`[notify.*]`) are passed through to the plugin as raw tables — the core stays
ignorant of their shape, so each plugin's own doc is authoritative for its
keys.

| Section | Key | Meaning (default) |
|---|---|---|
| `[server]` | `bind` | Listen address (`"0.0.0.0:8100"`) |
| `[storage]` | `driver` | `"sqlite"` (default) or `"memory"` (ephemeral, tests) |
| `[storage]` | `path` | SQLite file path (`"everasync.db"`; use `/app/data/everasync.db` in Docker) |
| `[policy]` | `enabled` | Master switch for the default policy (`true`) |
| `[policy]` | `sensitivity` | `"conservative"` (default) \| `"balanced"` \| `"high"` — how aggressively low-context messages are flagged |
| `[policy]` | `nudge_delay_secs` | Grace window before a private nudge; author self-correction cancels it (`150`) |
| `[policy]` | `min_confidence` | Minimum connector confidence before context is posted publicly (`0.7`) |
| `[policy.quiet_hours]` | `start`, `end` | Optional UTC window (`"22:00"` / `"07:00"`) with no nudges; `start > end` wraps midnight |
| `[charter]` | `rules` | Array of the team's own communication rules, cited by every nudge (defaults to the three built-in rules) |
| `[llm]` | `provider` | LLM provider id, e.g. `"anthropic"`. Omit the whole section to run heuristics-only |
| `[llm]` | `api_key_env` | Env var holding the API key (`"ANTHROPIC_API_KEY"`) |
| `[channels.slack]` | `signing_secret_env` | Env var with the Slack signing secret (`"SLACK_SIGNING_SECRET"`) |
| `[channels.slack]` | `bot_token_env` | Env var with the bot token (`"SLACK_BOT_TOKEN"`) |
| `[channels.discord]` | — | Stub in the MVP; present to prove channel swappability |
| `[connectors.github]` | `token_env` | Env var with a GitHub read token (`"GITHUB_TOKEN"`) |
| `[connectors.jira]` | `base_url`, `email`, `api_token_env` | Jira site URL, account email, and env var with the API token (`"JIRA_API_TOKEN"`) |
| `[connectors.gauzy]` | `base_url`, `token_env`, `tenant_id`, `organization_id`, `app_base_url` | Ever Gauzy API endpoint + Bearer token env var (`"GAUZY_API_TOKEN"`) + tenant/org ids + app URL for human task links — see [integrations/gauzy.md](integrations/gauzy.md) |
| `[connectors.gauzy.user_map]` | `<chat user id>` | Chat user id → Gauzy employee id mapping (static for MVP) |
| `[notify.novu]` | `api_key_env` | Env var with the Novu API key (`"NOVU_API_KEY"`); omit the section to disable digests |

Minimal working example:

```toml
[storage]
path = "/app/data/everasync.db"

[channels.slack]
signing_secret_env = "SLACK_SIGNING_SECRET"
bot_token_env = "SLACK_BOT_TOKEN"

[connectors.github]
token_env = "GITHUB_TOKEN"
```

## Reverse proxy / TLS

**Slack only delivers webhooks over HTTPS**, and Ever Async serves plain HTTP
on `:8100` — terminate TLS in front of it. Any standard front works: Caddy
(`reverse_proxy localhost:8100` — automatic certificates), nginx + certbot,
Traefik, or a Cloudflare Tunnel pointed at `http://localhost:8100`. Forward
requests **unmodified**: signature verification (Slack request signing) is
computed over the raw request body, so a proxy that re-encodes or buffers the
body incorrectly breaks ingress with `Verification` errors.

## Scaling later

SQLite is a deliberate MVP choice — "easy to run" beats scale we do not have
yet. When a deployment outgrows it, the `Storage` trait is the exit: a
Postgres implementation slots in behind the same four-table schema (events,
policies, nudges, contexts) without touching the pipeline or plugins. The
server itself is stateless-ish — the one in-process piece of state is the
nudge scheduler (a tokio delay map), so a restart drops pending nudges (an
accepted trade-off: missing one nudge beats double-nudging) and horizontal
scaling would need that scheduler externalized before running more than one
replica behind a load balancer. Until then: one instance, one SQLite file,
regular copies of `/app/data` as backup.
