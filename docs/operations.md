---
sidebar_position: 5
title: Operations
description: Metrics at /metrics with the full counter list, the digest, health checks, and the doctor command.
---

# Operations

Everything you need to know whether Ever Async is alive, working, and worth
keeping installed.

| Surface | What it answers |
| --- | --- |
| `GET /healthz` | Is the process up? |
| `GET /metrics` | What has it been doing? |
| `GET /api/v1/status` | What is registered? |
| `GET /api/v1/digest` | Was it worth it this week? |
| `everasync doctor` | Are the credentials still good? |

## Health check

```bash
curl -s http://localhost:8100/healthz     # → ok
```

`/healthz` returns the literal string `ok` and touches nothing — no database,
no plugin, no network. That is what makes it safe as a Kubernetes liveness and
readiness probe.

:::danger Never probe an expensive route
Pointing a probe at `/` or an `/api/v1/...` route makes a slow dependency
restart the pod, which makes the dependency slower. Use `/healthz`.
:::

## Metrics

```bash
curl -s http://localhost:8100/metrics
```

Prometheus text exposition format
(`text/plain; version=0.0.4; charset=utf-8`), served at the root path by
convention so a stock scrape config finds it with no path override. It is
outside the CORS layer — a scraper is not a browser.

Every metric is a **counter**. Series are sorted, so scrapes and diffs are
stable.

### The full counter list

| Counter | Labels | Meaning |
| --- | --- | --- |
| `ever_async_events_total` | `channel` | Messages observed |
| `ever_async_events_duplicate_total` | `channel` | Webhook redeliveries suppressed by idempotency |
| `ever_async_nudges_total` | `channel` | Private nudges delivered |
| `ever_async_nudges_cancelled_total` | — | Nudges dropped because the author self-corrected |
| `ever_async_rewrites_accepted_total` | `channel` | Suggested rewrites the author chose to post |
| `ever_async_context_cards_total` | `channel` | Context cards attached to threads |
| `ever_async_connector_calls_total` | `connector`, `outcome` | Connector resolutions. `outcome` ∈ `ok` · `error` · `timeout` |
| `ever_async_llm_calls_total` | `provider`, `operation`, `outcome` | LLM calls. `operation` ∈ `classify` · `suggest_rewrite`; `outcome` ∈ `ok` · `error` |
| `ever_async_ingress_rejected_total` | `reason` | Ingress rejected. `reason` ∈ `verification` · `error` |
| `ever_async_actions_total` | `channel`, `kind` | Outbound actions. `kind` ∈ `ephemeral` · `ephemeral_buttons` · `thread_reply` · `post` · `direct_message` · `replace` |

Sample scrape:

```
# HELP ever_async_events_total Messages observed, by channel.
# TYPE ever_async_events_total counter
ever_async_events_total{channel="slack"} 1842
# TYPE ever_async_nudges_total counter
ever_async_nudges_total{channel="slack"} 37
# TYPE ever_async_nudges_cancelled_total counter
ever_async_nudges_cancelled_total 61
# TYPE ever_async_connector_calls_total counter
ever_async_connector_calls_total{connector="github",outcome="ok"} 214
ever_async_connector_calls_total{connector="jira",outcome="timeout"} 3
```

:::note Counters are in-memory and reset on restart
There is no persistence behind the metric registry. Use `increase()` /
`rate()` in your queries rather than raw values, and read the
[digest](#the-digest) — which is computed from storage — for anything that must
survive a restart.

Counter names and label values carry **no message content**. `/metrics` is
unauthenticated and read-only, so keep it on a private network anyway.
:::

### What to actually watch

**Is it working at all?**

```promql
rate(ever_async_events_total[5m])          # traffic is arriving
increase(ever_async_ingress_rejected_total{reason="verification"}[1h])
```

Any sustained signature-rejection rate means a wrong signing secret, a proxy
rewriting the body, or host clock skew — see
[Self-hosting → Reverse proxy](./self-hosting.md#reverse-proxy--tls).

**Is it being useful, or annoying?** The three numbers that matter:

```promql
increase(ever_async_nudges_total[7d])
increase(ever_async_nudges_cancelled_total[7d])
increase(ever_async_rewrites_accepted_total[7d])
```

- A **high cancel ratio is good.** People are self-correcting inside the grace
  window; the nudge was never needed. That is the behaviour change you wanted.
- **`rewrites_accepted / nudges` is the honest quality signal.** If nobody ever
  presses **Post this**, the suggestions are not worth a click — change the
  model or drop the sensitivity.
- A rising `nudges_total` with a flat `rewrites_accepted_total` is the shape of
  a tool people are learning to ignore.

**Are the connectors healthy?**

```promql
sum by (connector) (rate(ever_async_connector_calls_total{outcome!="ok"}[15m]))
```

Timeouts are the interesting one: the per-connector budget is 6 seconds, and a
connector that times out is silently contributing nothing to every message.

**Is the AI layer earning its keep?**

```promql
sum by (provider, outcome) (rate(ever_async_llm_calls_total[15m]))
```

Errors on the primary with successes on a fallback is the
[chain](./ai/index.md#the-fallback-chain) doing its job. Errors on *every*
provider means the AI layer is effectively off and only heuristics are running
— which the product survives, but you should know about it.

## The digest

The value-proof loop: what did Ever Async actually do this week?

```bash
curl -s 'http://localhost:8100/api/v1/digest?days=7'
```

```json
{ "events_seen": 1842, "nudges_sent": 37, "context_items_attached": 96 }
```

`days` defaults to 7 and is clamped to 1–90. Unlike `/metrics`, this is
computed **from storage**, so it survives restarts.

Same thing from inside a channel, replied privately:

```
/async digest
```

```
📊 Ever Async — last 7 days
• Messages observed: 1842
• Private nudges sent: 37
• Context links attached: 96
```

### Delivery

```toml
[digest]
enabled = true
interval_hours = 168     # weekly
days = 7
channel = "slack"        # DM through this channel plugin
recipients = ["U0123ABC"]
notify = false           # also hand it to every notify provider (Novu, …)
```

Send one right now, without waiting for a schedule:

```bash
curl -X POST http://localhost:8100/api/v1/digest/send
```

This uses the `[digest]` settings for the window, the channel and the recipient
list.

:::caution The periodic loop is not started by `everasync serve` yet
`Pipeline::start_background` — which restores nudges that were pending at
shutdown **and** starts the scheduled digest loop — exists in the core but is
not called by the CLI today. In practice that means:

- **Scheduled** digests do not fire. Use `POST /api/v1/digest/send` from a cron
  job or a Kubernetes `CronJob`, which is a more observable schedule anyway.
- **Pending nudges do not survive a restart.** They are persisted, but nothing
  re-arms their timers on boot. A restart drops them — an accepted trade-off,
  since missing one nudge is strictly better than double-nudging.
:::

## `everasync doctor`

```bash
everasync doctor
everasync doctor --config /etc/everasync.toml
```

Loads the config, assembles **every** plugin exactly the way `serve` does, then
health-checks each channel and connector concurrently. Errors are collected as
text so one bad plugin never aborts the sweep.

```
✓ channel   slack
✓ connector github
✗ connector jira        jira /rest/api/3/myself returned 404
· llm        openrouter  anthropic/claude-sonnet-5
· llm        ollama      llama3.1:8b
```

Three markers:

| Marker | Meaning |
| --- | --- |
| `✓` | health check passed |
| `✗` | health check failed — counts toward the non-zero exit |
| `·` | **informational, not a verdict** |

The LLM chain is listed in routing order with `·` because `LlmProvider` has no
health check — probing one would spend tokens on every `doctor` run. It is
still the fastest way to see the whole chain and the model each rung is pointed
at, since `/api/v1/status` reports the router as a single provider.

**Exits non-zero when any check fails**, which is what makes it usable in CI
and after every credential rotation. With nothing configured it says so rather
than reporting a vacuous success.

What each check actually calls:

| Plugin | Health check |
| --- | --- |
| Slack | `auth.test` |
| GitHub | an authenticated API call |
| Jira | `GET /rest/api/3/myself` |
| Ever Gauzy | an authenticated API call with the tenant header |

`doctor` does **not** exercise the LLM chain or spend tokens. To verify a
provider, set `sensitivity = "balanced"`, post an ambiguous message, and watch
`ever_async_llm_calls_total`.

## Inventory

```bash
curl -s http://localhost:8100/api/v1/status | jq
```

```json
{"plugins":[
  {"id":"slack","name":"Slack","version":"0.1.0","kind":"channel"},
  {"id":"github","name":"GitHub","version":"0.1.0","kind":"connector"},
  {"id":"openrouter","name":"OpenRouter (+1 fallback)","version":"0.1.0",
   "kind":"llm","model":"anthropic/claude-sonnet-5"}
]}
```

An empty `plugins` array means no section matched — the most common cause of
"it does nothing". The LLM entry reports the **router**, so a chain shows as
its primary plus a fallback count; `everasync doctor` lists the rungs
individually.

## The rest of the API

| Route | Method | Purpose |
| --- | --- | --- |
| `/api/v1/status` | GET | Registered plugins |
| `/api/v1/charter` | GET · PUT | Read / replace the rules every nudge cites |
| `/api/v1/digest` | GET | Counters (`?days=N`, 1–90) |
| `/api/v1/digest/send` | POST | Deliver one digest now |
| `/api/v1/llm/models` | GET | Models the **primary** provider can be pointed at |
| `/api/v1/policies/{channel}/{conversation}` | GET · PUT | Per-conversation policy |

:::warning `/api/v1` and `/metrics` are unauthenticated
Permissive CORS on `/api/v1`, no auth on either. They are designed to sit
behind your own reverse proxy on a private network. **Do not expose them to the
internet without putting authentication in front.** Ingress is different — it
is protected by each platform's request signature.
:::

## Logs

`RUST_LOG` wins when set; otherwise Ever Async's own crates run at `debug` and
the ecosystem at `info`.

```bash
RUST_LOG=info everasync serve
RUST_LOG=ever_async_core::pipeline=debug,info everasync serve
```

Warnings worth alerting on:

| Log line | Meaning |
| --- | --- |
| `connector resolve timed out` | a connector is over its 6s budget on every message |
| `llm provider failed; trying next` | fine occasionally; constant means the primary is down |
| `nudge delivery failed` | the channel token lost a scope, or the bot was removed |
| `could not persist pending nudge` | storage problem — the nudge is scheduled in memory only |
| `duplicate delivery ignored` | normal. Platforms retry; this is dedup working |
