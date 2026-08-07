# Ever Async — Architecture

> Source → Ever Async → Target. A minimal Rust kernel in the middle of team
> communication; everything platform-specific is a swappable plugin.

## Design priorities (in order)

1. **Extreme speed / easy to run** — one static binary, one TOML file,
   embedded SQLite, zero external services required. `everasync serve` is a
   complete deployment. LLM and Novu are optional; the heuristic path costs
   microseconds and no tokens.
2. **Extreme modularity** — the core crate never names Slack, GitHub, or any
   platform. Four object-safe traits are the entire extension surface.
   Plugins depend on `ever-async-core` and nothing else; the CLI assembles
   them behind cargo features, so any plugin compiles out cleanly.
3. **Polite by default** — nudges are always private, sensitivity defaults to
   `conservative` (high precision over recall), and every nudge cites the
   team's own charter. False positives are the product's #1 kill risk.

## Crate tiers (mirrors ever-co/ever-os)

```
Tier 0  crates/core          ever-async-core      types · traits · pipeline · policy ·
                                                  metrics · storage
Tier 1  crates/plugins/*     channel-slack, channel-discord,
                             connector-github, connector-jira, connector-gauzy,
                             llm-shared + llm-{openai,openrouter,anthropic,
                                              gemini,grok,ollama,compat},
                             notify-novu
Tier 2  crates/server        axum HTTP surface (library)
        crates/cli           the `everasync` binary — the only place plugins meet
```

Dependency rule: **plugins depend only on Tier 0.** The core never depends on
a plugin. The CLI is the composition root. The single exception is
`llm-shared`, a Tier-1 crate that itself depends only on the core: it holds the
prompts and strict-JSON parsing every provider sends, so a new provider crate
is reduced to its HTTP shape and every provider judges messages identically.

## Choosing (and surviving) an AI provider

`[llm]` names a primary and an optional fallback chain. The CLI builds an
`LlmRouter` — itself an `LlmProvider` — that tries each in order, so the
pipeline never learns that more than one exists. When the primary rate-limits,
breaks, or hits a spend cap, the next answers instead of the feature silently
vanishing; a local Ollama is a good last entry. Every attempt is counted by
provider, operation, and outcome at `/metrics`.

The LLM layer is optional throughout: deterministic heuristics settle the
textbook cases for free, and the model is consulted only for the ambiguous
middle, only when sensitivity is `balanced` or `high`.

## The four traits

- `ChannelPlugin` — `ingest(IngressRequest) -> IngressOutcome` (verify
  signature, normalize webhooks into `InboundEvent`s / `SlashCommand`s /
  challenges) and `act(ChannelAction)` (ephemeral nudge, thread reply, DM).
- `ConnectorPlugin` — `resolve(ResolveQuery) -> Vec<ContextItem>`: turn
  extracted references ("the PR", `EVER-123`, "my last task") into concrete
  links with title/status/confidence, biased toward the author's recent work.
- `LlmProvider` — `classify` (the ambiguous middle) and `suggest_rewrite`
  (private nudge suggestions). Optional; the pipeline degrades gracefully.
- `NotifyProvider` — out-of-band delivery (weekly digests via Novu, email…).
  Optional.

## Pipeline walk

```
POST /ingress/{channel}
  └─ ChannelPlugin::ingest          ── signature check, normalize
       ├─ Challenge   → echoed      (Slack URL verification)
       ├─ Command     → policy CRUD (/async …, replied ephemerally)
       ├─ Interaction → button press on a nudge (see below)
       ├─ Joined      → post the charter to the new channel
       └─ Events      → spawned per event (webhooks are fast-acked):
            1 claim_event            ── idempotency gate; a webhook redelivery
                                        must never produce a second nudge
            2 record_event (storage)
            3 skip bots · thread replies cancel the author's pending nudge
            4 heuristic_classify     ── regex rules, deterministic
            5 LLM classify           ── only if heuristics were uncertain AND
                                        sensitivity ∈ {balanced, high}
            6 refs = prose refs + (policy.unfurl_links ? posted links : [])
              → all connectors concurrently (6s timeout each)
            7 confident context?     → public thread card, done
            8 low-context?           → persist + schedule a private nudge after
                                        the grace delay; author self-correction
                                        (thread reply / edit) cancels it
```

**Accepting a suggestion costs one click.** A nudge that carries a rewrite
ships with a *Post this* button whose payload contains the thread root and the
suggested text, so no server-side session exists to expire and a restart never
orphans a live button. Pressing it posts the rewrite into the thread, always
attributed to the author — the bot does not impersonate people.

Pending nudges are persisted and restored at startup, so a deploy no longer
drops the queue. Firing is still guarded by the self-correction check, so a
restored nudge that is no longer warranted is dropped rather than sent late.

## Sensitivity model

| | acts on |
|---|---|
| `conservative` (default) | textbook heuristic hits only (naked greeting, artifact-without-link) |
| `balanced` | + LLM verdicts with confidence ≥ 0.8 |
| `high` | + LLM verdicts with confidence ≥ 0.6 |

## Storage

`Storage` trait; `SqliteStorage` (embedded, default, single file) and
`MemoryStorage` (tests/ephemeral). Postgres later as a third impl — schema is
four tables (events, policies, nudges, contexts). No ORM; storage is not the
interesting part of this system and must never become a deployment burden.

## Config

One TOML file; per-plugin sections passed through as raw tables
(`[channels.slack]`, `[connectors.gauzy]`…), each plugin deserializes its own
shape — the core stays ignorant of plugin config. Secrets are always
`*_env = "VAR_NAME"` indirections; values live only in the environment.

## Why not X

- **Why not Novu as the core bus?** Novu Connect (June 2026) is excellent for
  *outbound* agent messaging across channels, but Ever Async's differentiator
  is the *inbound* side: signature-verified webhook ingest, classification,
  and in-context actions (ephemeral nudges, thread replies) that need native
  platform APIs. Novu therefore rides as an optional `NotifyProvider` for
  digests/fallbacks, not as the spine.
- **Why in-process plugins, not WASM/dylibs?** MVP favors one static binary
  and zero loader complexity. The trait surface is deliberately WASM-friendly
  (plain data in/out, no lifetimes in signatures) so an ever-os-style
  `wasm32-wasip1` guest ABI can follow without redesign.
- **Why SQLite?** "Easy to run" beats scale we don't have yet. The trait
  boundary keeps the exit open — and it has been used: `Storage` now has four
  implementations (memory, rusqlite, tokio-postgres, and a SeaORM one that
  covers SQLite/Postgres/MySQL from a single query set), with nothing above the
  storage layer aware of which is running.

## Future direction (post-MVP, explicitly out of scope now)

Async *work*, not just async *messages*: someone posts a file → Ever Async
reviews/prepares it → the next person wakes up to ready context. The
`ConnectorPlugin`/`ChannelPlugin` split already models this (sources that
produce artifacts, targets that receive prepared context); a `WorkerPlugin`
tier will slot in beside them.
