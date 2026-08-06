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
Tier 0  crates/core          ever-async-core      types · traits · pipeline · policy · storage
Tier 1  crates/plugins/*     channel-slack, channel-discord,
                             connector-github, connector-jira, connector-gauzy,
                             llm-anthropic, notify-novu
Tier 2  crates/server        axum HTTP surface (library)
        crates/cli           the `everasync` binary — the only place plugins meet
```

Dependency rule: **plugins depend only on Tier 0.** The core never depends on
a plugin. The CLI is the composition root.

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
       ├─ Challenge → echoed        (Slack URL verification)
       ├─ Command   → policy CRUD   (/async …, replied ephemerally)
       └─ Events    → spawned per event (webhooks are fast-acked):
            1 record_event (storage)
            2 skip bots · thread replies cancel the author's pending nudge
            3 heuristic_classify     ── regex rules, deterministic
            4 LLM classify           ── only if heuristics were uncertain AND
                                        sensitivity ∈ {balanced, high}
            5 extract_refs → all connectors concurrently (6s timeout each)
            6 confident context?     → public thread card, done
            7 low-context?           → schedule private nudge after grace
                                        delay; author self-correction
                                        (thread reply / edit) cancels it
```

The nudge scheduler is an in-process `tokio` delay map keyed by message; a
restart drops pending nudges — accepted MVP trade-off (missing one nudge is
strictly better than double-nudging).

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
  boundary keeps the exit open.

## Future direction (post-MVP, explicitly out of scope now)

Async *work*, not just async *messages*: someone posts a file → Ever Async
reviews/prepares it → the next person wakes up to ready context. The
`ConnectorPlugin`/`ChannelPlugin` split already models this (sources that
produce artifacts, targets that receive prepared context); a `WorkerPlugin`
tier will slot in beside them.
