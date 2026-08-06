# Ever Async

**The open-source context layer for async work.**

Ever Async sits in the middle of your team's communication — **Source → Ever Async → Target** — and makes every message actionable without a ten-message discovery process.

You've seen these messages:

> "Hi team, can I get some help please?" *(help with… what?)*
> "I finished the PR, can someone review it?" *(which PR? no link)*
> "Finished my last task, what should I do next?" *(what task?)*

Hours die between "Hi" and the actual question. Ever Async fixes the loop:

- 🔎 **Auto-context**: when someone says "the PR" or "my last task", Ever Async resolves it through your connected tools (GitHub, Jira, Ever Gauzy, …) and attaches the link + status right in the thread.
- 👋 **Private nudges**: when a message has no context and the author doesn't fix it within a grace window, they get a **private** (only-they-see-it) nudge with a suggested rewrite. Never public. Never shaming.
- 📏 **Your charter, not our opinions**: nudges cite your team's own communication rules — editable per workspace.
- 📊 **Weekly digest**: what got nudged, what got enriched, how response times moved.

## How it works

```
  Slack · Discord · …            EVER ASYNC CORE                GitHub · Jira · Gauzy · …
 ┌──────────────────┐   ┌──────────────────────────────────┐   ┌──────────────────┐
 │  Channel plugins  │──▶│ classify → enrich → decide → act │◀──│ Connector plugins │
 │  (ingress/egress) │◀──│   policy · charter · scheduler   │   │ (context lookup)  │
 └──────────────────┘   └────────────┬─────────────────────┘   └──────────────────┘
                          ┌──────────┴──────────┐
                          │ LLM & Notify plugins │   (Anthropic · Novu — both optional)
                          └─────────────────────┘
```

The core is a minimal Rust kernel that knows **only traits** — every platform, tool, and provider is a swappable plugin:

| Kind | Trait | Ships in MVP |
|---|---|---|
| Channel | `ChannelPlugin` | Slack (full), Discord (stub) |
| Connector | `ConnectorPlugin` | GitHub, Jira, **Ever Gauzy** |
| LLM | `LlmProvider` | Anthropic Claude (optional — heuristics work without it) |
| Notify | `NotifyProvider` | Novu (optional) |

## Quickstart

```bash
# One binary, one config file, embedded SQLite. That's it.
cargo build --release
./target/release/everasync init          # writes everasync.toml
./target/release/everasync serve         # http://0.0.0.0:8100
```

Point your Slack app's Events API at `POST /ingress/slack/events`, the `/async` slash command at `POST /ingress/slack/commands`, and you're live. See [docs/channels/slack.md](docs/channels/slack.md).

Secrets never live in config — `everasync.toml` names environment variables (`bot_token_env = "SLACK_BOT_TOKEN"`), the environment holds the values.

## `/async` in chat

```
/async status | on | off
/async sensitivity high|balanced|conservative
/async delay <seconds>
/async charter
/async digest
```

## Monorepo layout

```
crates/core/                 # the kernel: types, traits, pipeline, policy, storage
crates/plugins/<name>/       # channel-slack, connector-github, connector-jira,
                             # connector-gauzy, llm-anthropic, notify-novu, …
crates/server/               # axum HTTP surface (webhooks + dashboard API)
crates/cli/                  # the `everasync` binary (feature-gated plugin assembly)
packages/apps/dashboard/     # SolidJS admin dashboard
docs/                        # product, architecture, integration specs
```

Extreme modularity is the point: `crates/core` never names a platform, plugins depend only on `crates/core`, and every plugin is a cargo feature you can compile out. Adding a channel = one new crate implementing four methods. See [ARCHITECTURE.md](ARCHITECTURE.md).

## Ever Gauzy integration

Ever Async connects to the [Ever Gauzy](https://github.com/ever-co/ever-gauzy) platform the same way it connects to Jira — as a context source. Gauzy users will configure it from *inside* Gauzy (Integrations → Ever Async), following Gauzy's standard `integration-<name>` plugin pair. Contract: [docs/integrations/gauzy.md](docs/integrations/gauzy.md).

## Status

Early MVP under active development. The direction is bigger than messages: Ever Async is a platform for **async work** — someone does something → Ever Async adds the context the next person needs → work continues across time zones. Files, reviews, and handoffs come after messages.

## License

[Apache-2.0](LICENSE) © Ever Co. LTD
