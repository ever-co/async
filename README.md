# Ever Async

**The open-source context layer for async work.**

Ever Async sits in the middle of your team's communication — **Source → Ever Async → Target** — and makes every message actionable without a ten-message discovery process.

You've seen these messages:

> "Hi team, can I get some help please?" *(help with… what?)*
> "I finished the PR, can someone review it?" *(which PR? no link)*
> "Finished my last task, what should I do next?" *(what task?)*

Hours die between "Hi" and the actual question. Ever Async fixes the loop:

- 🔎 **Auto-context** — when someone says "the PR" or "my last task", Ever Async resolves it through your connected tools (GitHub, Jira, Ever Gauzy) and attaches the link + live status right in the thread.
- 🔗 **Enriched links** — when a link *is* posted, the card shows what the platform preview can't: approved, blocked, in review, who owns it.
- 👋 **Private nudges** — when a message has no context and the author doesn't fix it within a grace window, they get a **private** (only-they-see-it) nudge with a suggested rewrite and a one-click **Post this** button. Never public. Never shaming.
- 📏 **Your charter, not our opinions** — nudges cite your team's own communication rules, editable per workspace and posted when the bot joins a channel.
- 📊 **Weekly digest** — what got nudged, what got enriched, how the numbers moved.

## Hosted surfaces

| Host | What |
|---|---|
| [async.ever.co](https://async.ever.co) | Product site |
| [app-async.ever.co](https://app-async.ever.co) | Dashboard |
| [api-async.ever.co](https://api-async.ever.co) | API + webhook ingress |
| [docs-async.ever.co](https://docs-async.ever.co) | Documentation |

## How it works

```
  Slack · Discord · …            EVER ASYNC CORE                GitHub · Jira · Gauzy · …
 ┌──────────────────┐   ┌──────────────────────────────────┐   ┌──────────────────┐
 │  Channel plugins  │──▶│ classify → enrich → decide → act │◀──│ Connector plugins │
 │  (ingress/egress) │◀──│   policy · charter · scheduler   │   │ (context lookup)  │
 └──────────────────┘   └────────────┬─────────────────────┘   └──────────────────┘
              ┌─────────────┬─────────┴────────┬──────────────┐
              │ LLM &       │ Auth plugins     │ Storage      │
              │ Notify      │ token · local ·  │ sqlite · pg  │
              │ (optional)  │ SSO (5 IdPs)     │ · orm · mem  │
              └─────────────┴──────────────────┴──────────────┘
```

The core is a minimal Rust kernel that knows **only traits** — every platform, tool, and provider is a swappable plugin. **Five object-safe traits are the entire extension surface:**

| Kind | Trait | Ships today |
|---|---|---|
| Channel | `ChannelPlugin` | Slack (full, incl. interactivity), Discord (Ed25519 interactions, `/async`, buttons + full REST egress; no Gateway, so no message classification) |
| Connector | `ConnectorPlugin` | GitHub, Jira, **Ever Gauzy** |
| LLM | `LlmProvider` | OpenAI · OpenRouter · Anthropic · Gemini · Grok · Ollama · any OpenAI-compatible endpoint |
| Notify | `NotifyProvider` | Novu |
| Auth | `AuthProvider` | `token` (static API tokens) · `local` (Argon2id users) · `oauth` (browser SSO: Slack · Discord · GitHub · Google · **Ever Gauzy**) |

Storage sits behind its own `Storage` trait with four implementations — `memory`, `sqlite` (default), `postgres`, and `orm` (SeaORM: SQLite/Postgres/MySQL from one query set) — selected by one config line.

Every one is a cargo feature you can compile out. The LLM layer is **entirely optional** — the deterministic heuristics cost no tokens and run in microseconds.

## Authentication and tenancy

**Off by default, on purpose.** `[auth] mode` defaults to `local_trusted`: no credential is required and every caller is the local board principal — the right default for a private network, and the wrong one for a public hostname, because `/api/v1` is writable. 🛑 **Read [docs/security.md](docs/security.md) before you publish a hostname.**

```toml
[auth]
mode = "authenticated"
provider = "oauth"                       # or "token" (machines) / "local" (passwords)

[auth.providers.oauth]
base_url = "https://app-async.ever.co"   # callbacks are built from this
allowed_domains = ["your-team.com"]      # [] means anyone with a Google account

[auth.providers.oauth.slack]
client_id = "1234567890.1234567890"
client_secret_env = "EVERASYNC_SLACK_CLIENT_SECRET"
```

Roles are ordinal — `viewer < operator < board`. A provider's access token is treated as **opaque**: it is presented back to the provider and whatever the provider answers is the identity. No signature check, no JWT decode, and no config key that accepts a signing key.

The same binary supports a trusted private installation or authenticated tenant workspaces. With SSO, a new verified identity receives its own tenant unless an existing membership or verified workspace binding applies. Users can create another tenant and switch among their memberships. Tenant management checks the stored membership; supplying another tenant's ID does not grant access. Details: [docs/architecture-multitenancy.md](docs/architecture-multitenancy.md) · [docs/sso-setup.md](docs/sso-setup.md).

With connection management enabled, each tenant saves its own Slack, Discord and Gauzy connections in the dashboard. Multiple chat installations can run together, and saved credentials are encrypted with the deployment's stable connection key. Operators register the sign-in application once per environment; tenants configure their own integrations afterward. Start with the [community registration walkthrough](docs/community-setup.md), then [manage connections](docs/connections.md).

### Pick your AI, or several

```toml
[llm]
provider = "openrouter"      # primary
fallback = ["ollama"]        # takes over when the primary rate-limits or errors

[llm.providers.openrouter]
api_key_env = "OPENROUTER_API_KEY"
model = "anthropic/claude-sonnet-5"

[llm.providers.ollama]       # local, no key, nothing leaves your network
model = "llama3.1:8b"
```

OpenRouter puts hundreds of models one config line away and the dashboard lists them live. Ollama makes a good last resort — if every hosted provider is down, a local model still answers.

## Quickstart

```bash
cargo build --release
./target/release/async init          # writes a commented everasync.toml
./target/release/async doctor        # assemble everything, health-check it,
                                     #   and say whether the API is exposed
./target/release/async serve         # http://0.0.0.0:8100
```

The command has four names for one program: `async` is the short one, and `ever-async`, `ever async` (through the `ever` launcher) and `everasync` do exactly the same.

A fourth subcommand, `async auth`, mints the credentials `[auth]` consumes (`auth token`, `auth hash`). It is offline — it never touches a server.

Point your Slack app's Events API at `POST /ingress/slack/events`, the `/async` command at `/ingress/slack/commands`, and interactivity at `/ingress/slack/interactions`. Full setup: [docs/channels/slack.md](docs/channels/slack.md).

Secrets never live in config — `everasync.toml` names environment variables (`bot_token_env = "SLACK_BOT_TOKEN"`), the environment holds the values.

## `/async` in chat

```
/async status | on | off
/async sensitivity high|balanced|conservative
/async delay <seconds>
/async unfurl on|off
/async charter
/async digest
```

## Monorepo layout

```
crates/core/                 # the kernel: types, traits, pipeline, policy, metrics,
                             #   storage (memory + sqlite), auth, tenancy
crates/plugins/<name>/       # 2 channels, 3 connectors, 7 LLM providers + llm-shared,
                             #   1 notify, 3 auth, 2 storage backends
crates/server/               # axum HTTP surface (webhooks + dashboard API + /metrics + SSO)
crates/cli/                  # the `async` / `ever-async` / `everasync` binary (feature-gated plugin assembly)
packages/apps/dashboard/     # SolidJS admin dashboard
packages/apps/docs/          # Docusaurus documentation site
docs/                        # documentation content
.deploy/                     # container build files
```

Adding a channel means one new crate implementing four methods. See [ARCHITECTURE.md](ARCHITECTURE.md). Toolchain: pinned to **Rust 1.94** in `rust-toolchain.toml` (a SeaORM/sqlx dependency floor); the workspace MSRV is **1.85**.

## Observability

`GET /metrics` exposes Prometheus counters: messages observed, duplicate webhooks suppressed, nudges sent/cancelled, rewrites accepted, context cards attached, connector outcomes, and LLM calls by provider and outcome. It is **not** on the public allowlist. Under authenticated mode it accepts the active provider's viewer credential, or an explicitly configured metrics-only bearer token. The latter keeps monitoring working with OAuth without granting access to tenant APIs; see the [registration walkthrough](docs/community-setup.md#current-authentication-limits).

## Ever Gauzy integration

Two independent halves, and it is worth not confusing them:

- **As a context source** — Configure Integrations → Ever Async in your Gauzy organization, select projects and chat-user mappings, then save its one-time integration credentials in your Async tenant's Connections page. The connector resolves task context within that organization and project selection. Static `[connectors.gauzy]` configuration remains available for private installations. Contract: [docs/connectors/ever-gauzy.md](docs/connectors/ever-gauzy.md).
- **As an identity provider** — `[auth.providers.oauth.gauzy]` lets someone signed in at `app.gauzy.co` sign in to the Ever Async dashboard through Gauzy's OAuth 2.0 authorization-code server, landing in the tenant their Gauzy `tenantId` is bound to. Contract: [docs/integrations/gauzy-sso.md](docs/integrations/gauzy-sso.md).

## License

[Apache-2.0](LICENSE) © Ever Co. LTD
