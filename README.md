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
                          ┌──────────┴──────────┐
                          │ LLM & Notify plugins │   (7 AI providers · Novu — all optional)
                          └─────────────────────┘
```

The core is a minimal Rust kernel that knows **only traits** — every platform, tool, and provider is a swappable plugin:

| Kind | Trait | Ships today |
|---|---|---|
| Channel | `ChannelPlugin` | Slack (full, incl. interactivity), Discord (interactions + egress; no Gateway, so no message classification) |
| Connector | `ConnectorPlugin` | GitHub, Jira, **Ever Gauzy** |
| LLM | `LlmProvider` | OpenAI · OpenRouter · Anthropic · Gemini · Grok · Ollama · any OpenAI-compatible endpoint |
| Notify | `NotifyProvider` | Novu |

Every one is a cargo feature you can compile out. The LLM layer is **entirely optional** — the deterministic heuristics cost no tokens and run in microseconds.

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
./target/release/everasync init          # writes a commented everasync.toml
./target/release/everasync serve         # http://0.0.0.0:8100
```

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
crates/core/                 # the kernel: types, traits, pipeline, policy, metrics, storage
crates/plugins/<name>/       # channels, connectors, 7 LLM providers, notify
crates/server/               # axum HTTP surface (webhooks + dashboard API + /metrics)
crates/cli/                  # the `everasync` binary (feature-gated plugin assembly)
packages/apps/dashboard/     # SolidJS admin dashboard
packages/apps/docs/          # Docusaurus documentation site
docs/                        # documentation content
.deploy/                     # container build files
```

Adding a channel means one new crate implementing four methods. See [ARCHITECTURE.md](ARCHITECTURE.md).

## Observability

`GET /metrics` exposes Prometheus counters: messages observed, duplicate webhooks suppressed, nudges sent/cancelled, rewrites accepted, context cards attached, connector outcomes, and LLM calls by provider and outcome.

## Ever Gauzy integration

Ever Async connects to [Ever Gauzy](https://github.com/ever-co/ever-gauzy) the same way it connects to Jira — as a context source. Gauzy users configure it from *inside* Gauzy (Integrations → Ever Async). Contract: [docs/integrations/gauzy.md](docs/integrations/gauzy.md).

## License

[Apache-2.0](LICENSE) © Ever Co. LTD
