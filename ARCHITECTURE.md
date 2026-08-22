# Ever Async — Architecture

> Source → Ever Async → Target. A minimal Rust kernel in the middle of team
> communication; everything platform-specific is a swappable plugin.

## Design priorities (in order)

1. **Extreme speed / easy to run** — one static binary, one TOML file,
   embedded SQLite by default, zero external services required. `everasync
   serve` is a complete deployment. LLM, Novu and auth are all optional; the
   heuristic path costs microseconds and no tokens.
2. **Extreme modularity** — the core crate never names Slack, GitHub, or any
   platform. Five object-safe traits are the entire extension surface.
   Plugins depend on `ever-async-core` and nothing else; the CLI assembles
   them behind cargo features, so any plugin compiles out cleanly.
3. **Polite by default** — nudges are always private, sensitivity defaults to
   `conservative` (high precision over recall), and every nudge cites the
   team's own charter. False positives are the product's #1 kill risk.

## Toolchain

`rust-toolchain.toml` pins **1.94**; the workspace `rust-version` (MSRV) is
**1.85**, and `clippy.toml` pins `msrv = "1.85"` to match. That split is
deliberate and mirrors ever-os: the toolchain tracks what *dependencies* need
(SeaORM 2 and the sqlx 0.9 stack under it declare `rust-version = 1.94`, and
cargo refuses to build them on anything older), the MSRV tracks what the *code*
needs. `ever-async-storage-orm` is the only crate that needs 1.94, and it says so
in its own `rust-version`. Edition 2021, `rustfmt.toml` `max_width = 100`.

## Crate tiers (mirrors ever-co/ever-os)

```
Tier 0  crates/core          ever-async-core      types · traits · pipeline · policy ·
                                                  metrics · storage (memory + sqlite) ·
                                                  auth · tenancy
Tier 1  crates/plugins/*     channels    channel-slack, channel-discord
                             connectors  connector-github, connector-jira, connector-gauzy
                             llm         llm-shared + llm-{openai,openrouter,anthropic,
                                                            gemini,grok,ollama,compat}
                             notify      notify-novu
                             auth        auth-token, auth-local, auth-oauth
                             storage     storage-postgres, storage-orm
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

## The five traits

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
- `AuthProvider` — `authenticate(Credential) -> Principal`, plus an optional
  `login` for providers that issue sessions. Optional: with none configured the
  server stays in `AuthMode::LocalTrusted` and every caller is the local board
  principal. This is the trait `ever-co/ever-os` specifies in
  `docs/spec/15-auth-and-deployment.md` but never implemented; the shape is kept
  identical so an ever-os provider lifts across unchanged.

Two rules bind every `AuthProvider`: **every** failure returns
`AsyncError::Unauthorized` with the same generic message (the discriminator goes
to a `tracing` event, so a caller cannot enumerate users), and any secret
comparison is constant-time.

## Auth and tenancy

Three auth providers ship — `token` (static `user:role:secret` entries),
`local` (Argon2id users → sessions), and `oauth` (browser SSO against **five**
identity providers: Slack, Discord, GitHub, Google and Ever Gauzy). `[auth]
provider` names exactly one. Roles are ordinal: `viewer < operator < board`.

A provider's access token is treated as **opaque** — presented back to the
provider, and whatever the provider answers *is* the identity. No signature
check, no JWT decode, and no config key that accepts a signing key: Ever Gauzy
signs every token in every tenant with one global HS256 secret, so holding it
would mean being able to mint tokens for anyone.

`Principal` carries the tenant it is acting in plus every tenant it may switch
to, and **every scoped storage call derives its tenant from that verified
principal** — never from a path segment, query parameter, header or body field.
`POST /api/v1/auth/switch-tenant` is the only place a tenant id travels inbound;
it is checked against the caller's own memberships and re-issues the session.
Self-hosting is a tenant count of one, not a special case.

`crates/server` re-exports `OAuthProvider` concretely because the browser flow
needs `authorize_url` / `exchange` / `mint_session`, none of which the
type-erased trait object can express. Registering the provider without also
handing the server that concrete handle compiles, starts, and then 404s every
login route.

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

**Pending nudges survive a restart.** They are persisted, and
`Pipeline::start_background` re-arms them at boot — called once from
`ever_async_server::run_with_sso`, which `run` delegates to, so the serve path
restores exactly once whether or not SSO is compiled in. A restored nudge still
goes through the ordinary fire path, so the self-correction check and the claim
both apply: one that is no longer warranted is dropped rather than sent late.

**Not every overdue nudge is worth sending, and boot is where that is decided.**
A nudge that came due while the process was down has no waiting left to do, so
the naive restore fires it the moment storage answers. That is right after a
30-second rolling deploy and wrong after a two-hour outage, where it means a pile
of nudges arriving together about messages nobody is reading any more —
the single most annoying thing a product premised on not being annoying can do.
So `start_background` re-arms a nudge only if it is due in the future or overdue
by no more than `[nudges] max_overdue_secs` (default 15 min ≈ 6× the default
grace period, longer than any ordinary restart, far shorter than an outage).
Anything staler is **claimed and dropped**: claimed rather than skipped, so the
row is consumed once fleet-wide instead of being reconsidered on every boot
forever, and `ever_async_nudges_stale_dropped_total` moves once — after an
incident, that counter is the number of messages the downtime cost.

**The nudge scheduler is per process, and that is fine.** `NudgeScheduler`
(`crates/core/src/scheduler.rs`) is a `DashMap` of `tokio` timers with nothing in
it that crosses a process, so with N replicas the same nudge is armed N times and
all N timers fire — the restore above is global, so boot is the biggest fan-out
of all. Timers are *not* the coordination mechanism; storage is. The fire path
runs two checks in order:

1. **Self-correction** — `has_author_followup`, a pure read that returns the same
   answer on every replica.
2. **`claim_pending_nudge`** — a single atomic `DELETE … WHERE tenant = ? AND
   message_key = ?` whose affected-row count *is* the answer. Exactly one caller
   in the fleet wins; the losers log at `debug`, bump
   `ever_async_nudges_claim_lost_total`, and do nothing.

The claim comes **second** on purpose: it is irreversible (the row is deleted and
nothing re-creates it), so it is taken as late as possible, immediately before
the send. It also travels — `cancel_nudge` deletes the row, so a timer surviving
on another replica after a **Dismiss** or an `/async off` finds nothing to win.
That was the second double-nudge path, and the nastier one, because neither of
those leaves an author follow-up behind for the self-correction check to find.

Consequence, accepted deliberately: delivery is **at-most-once**. A nudge whose
send fails after the claim is gone rather than retried — putting the row back
would turn a delivery that timed out but actually landed into a second nudge
hours later.

🛑 The **digest loop** has had no such treatment: it is a plain per-process
`tokio::time::interval`, so N replicas deliver N digests. `start_background`
starts it only when `[digest] enabled = true`, and the default is `false` — so
wiring the restore into `serve` did not turn digests on for anyone. Keep
`[digest]` disabled while `replicas > 1`, or drive
`POST /api/v1/digest/send` from a single external cron.

## Sensitivity model

| | acts on |
|---|---|
| `conservative` (default) | textbook heuristic hits only (naked greeting, artifact-without-link) |
| `balanced` | + LLM verdicts with confidence ≥ 0.8 |
| `high` | + LLM verdicts with confidence ≥ 0.6 |

## Storage

One `Storage` trait, four implementations, chosen at runtime by
`[storage] driver`:

| `driver` | Impl | Crate |
|---|---|---|
| `memory` | `MemoryStorage` | `crates/core` |
| `sqlite` **(default)** | `SqliteStorage` (rusqlite) | `crates/core`, `sqlite` feature |
| `postgres` | `PostgresStorage` (tokio-postgres + deadpool) | `crates/plugins/storage-postgres` |
| `orm` | `OrmStorage` (SeaORM — SQLite/Postgres/MySQL from one query set, versioned migrations) | `crates/plugins/storage-orm` |

An unrecognised driver id is a startup error listing what the binary supports,
never a silent fallback. Nothing above the storage layer knows which backend is
running.

Ten tables. Seven are tenant-scoped — `events`, `seen_events`, `policies`,
`settings`, `pending_nudges`, `nudges`, `contexts` — with `tenant` leading every
primary key and index (without it a single global `settings.key='charter'` row
would cap the deployment at one charter). Three are tenancy-only: `tenants`,
`memberships`, `workspace_bindings`. A pre-tenancy database is migrated in place,
one table per transaction, with every existing row assigned to `DEFAULT_TENANT`.

The hand-written SQLite and Postgres backends drifted from each other — the
Postgres one grew indexes the SQLite one never got — which is why `orm` describes
the schema **once**, in `crates/plugins/storage-orm/src/migration/`. It ships
*beside* the other two rather than replacing them, and adopts an existing
`everasync.db` in place, so switching is one word and reversible.

## Config

One TOML file; per-plugin sections passed through as raw tables
(`[channels.slack]`, `[connectors.gauzy]`…), each plugin deserializes its own
shape — the core stays ignorant of plugin config. Secrets are always
`*_env = "VAR_NAME"` indirections; values live only in the environment.

Assembly rules: an **absent** section silently disables its plugin (compiled in,
unregistered); a **present but rejected** section is a hard startup error.
`[llm]` and `[auth]` are the exception in one direction — naming a provider with
no matching `providers.<id>` section is an error, and for `[auth]` booting anyway
would serve a writable API with no credential. `[storage]` is not optional at
all.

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
