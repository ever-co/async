---
sidebar_position: 3
title: Ever Gauzy
description: Resolve "my last task" into a Gauzy task with its status — plus the two-repo integration contract with ever-co/ever-gauzy.
---

# Ever Gauzy connector

Resolves *"my last task"* style references into links and status from the
author's [Ever Gauzy](https://gauzy.co) workspace, so the same message that
would resolve a PR on GitHub resolves a task in Gauzy.

This page covers both halves of the integration: the connector that ships in
this repo, and the Gauzy-side plugin pair that will replace its hand-maintained
parts.

## 1. The connector (this repo) — shipping

`crates/plugins/connector-gauzy` implements `ConnectorPlugin` against the Gauzy
REST API.

```toml
[connectors.gauzy]
token_env = "GAUZY_API_TOKEN"            # required — Bearer token; value in the env only
tenant_id = "..."                        # required — Gauzy tenant
organization_id = "..."                  # required — Gauzy organization
base_url = "https://api.gauzy.co"        # optional — this is the default
app_base_url = "https://app.gauzy.co"    # optional — this is the default, used to build human task URLs

# chat user id -> Gauzy employee id
[connectors.gauzy.user_map]
U0123ABC = "gauzy-employee-uuid"
```

| Key | Required | Default | Meaning |
| --- | --- | --- | --- |
| `token_env` | ✅ | — | Env var holding a Gauzy API token (`Authorization: Bearer …`) |
| `tenant_id` | ✅ | — | Gauzy tenant id (also sent as the `Tenant-Id` header) |
| `organization_id` | ✅ | — | Gauzy organization id |
| `base_url` | — | `https://api.gauzy.co` | API endpoint; point at a self-hosted Gauzy |
| `app_base_url` | — | `https://app.gauzy.co` | Web app root, used to build task links a human can click |
| `[…user_map]` | — | empty | Chat user id → Gauzy employee id |

Self-hosted Gauzy:

```toml
[connectors.gauzy]
base_url = "https://api.gauzy.acme.internal"
app_base_url = "https://app.gauzy.acme.internal"
token_env = "GAUZY_API_TOKEN"
tenant_id = "..."
organization_id = "..."
```

### How it resolves

**Links first**, then inference. The two paths are separate, and only the second
one needs a `user_map` entry.

**1 — Task links the author already posted** (needs `[policy] unfurl_links`, on
by default). Any URL on the `app_base_url` host that names a task id is claimed,
the task is fetched, and it is returned at **0.95**. A linked task is shown
**whatever its status** — "completed" is exactly the answer the reader of that
link needs — and no `user_map` entry is involved, because the id is exact. A URL
on any other host is silently left to the other connectors: no item, no error.

**2 — Vague references** (*"my last task"*):

1. Map `author.id` through `user_map` to a Gauzy employee id. **No mapping →
   no result** (a normal answer, not an error).
2. Pull that employee's short recent tail of tasks (10 per resolve).
3. Drop the ones that are clearly finished. Statuses treated as closed are
   `completed`, `done`, `closed`, `cancelled`, `canceled` — matched
   case-insensitively. **A missing or unrecognised status counts as open**, on
   the principle that a stale candidate beats a silently dropped one.
4. Drop any task already answered from a link in step 1, so the same task is
   never offered twice.
5. Score by recency plus title-token overlap with the message text, capped at
   `0.80`.
6. Return `ContextItem { kind: Task, url, status, confidence }`.

Inferred items all point at the tasks **dashboard** rather than a single task:
Gauzy's per-task deep-link route varies by workspace layout, and a link that
lands somewhere wrong is worse than one that lands on the list. A task resolved
from a posted URL keeps **the URL as posted**, which is known to work.

| Path | Confidence |
| --- | --- |
| Named by a **URL** in the message | **0.95** |
| Inferred — most recent open task, by recency + title overlap | ≤ **0.80** (the cap) |

### The 0.8 confidence cap on *inferred* matches

Every **inferred** Gauzy item is capped at **0.80**, no matter how good the match
looks. A pasted link is exempt, because it is not a guess:

```rust
/// Hard ceiling on confidence: user_map and the task filter are hand-mapped
/// approximations until the Gauzy-side integration exists, so this connector
/// can never be certain it found what the author meant.
const CONFIDENCE_CAP: f32 = 0.8;
```

The cap is honest about what the MVP knows. A hand-maintained user map can be
stale, and "the author's most recent open task" is an inference, not a lookup.
With the default `[policy] min_confidence = 0.7` a good Gauzy match still posts
a card; raise the threshold above `0.8` and this connector stops posting
*inferred* matches publicly at all — which is the intended escape hatch if the
mapping is not trustworthy yet. Links keep working, because a link is exact.

A link is still scored below the `0.99` GitHub and Jira use, because the Gauzy
deep-link shape is not finalized and the route matched may not stay the canonical
one.

Scoring, for reference: the most recently active task starts at `0.5` and each
older one loses `0.05` (floor `0.1`); title-token overlap with the message adds
up to `0.4`; the total is then capped.

### Auth for the MVP

A Gauzy personal API token with read scope on tasks. Every request carries
`Authorization: Bearer …` and the `Tenant-Id` header. The token is never
logged — the connector's `Debug` implementation is written by hand specifically
to print `<redacted>` instead.

## 2. The Gauzy side (`ever-co/ever-gauzy`) — next

`integration-ever-async` follows Gauzy's standard integration plugin pair, the
same shape as `integration-github` / `integration-github-ui`:

- **`packages/plugins/integration-ever-async`** — NestJS plugin. Stores the
  Ever Async server URL, issues and rotates the API token the connector uses,
  manages the user ↔ employee mapping, and exposes integration settings CRUD.
- **`packages/plugins/integration-ever-async-ui`** — Angular UI under
  *Integrations → Ever Async*: a connect wizard (paste the Ever Async URL →
  verify), the mapping table, and per-project enable.

**User story:** register in Gauzy → Integrations → Ever Async → configure the
connection → Ever Async starts bringing Gauzy context (tasks, projects) into
Slack exactly like it does from Jira and GitHub.

When that lands it replaces the two hand-maintained parts of the MVP:

| MVP today | After `integration-ever-async` |
| --- | --- |
| Hand-issued personal API token | Integration-scoped credentials, rotatable from Gauzy |
| Static `[connectors.gauzy.user_map]` | Mapping managed in the Gauzy UI |
| Confidence capped at 0.80 | The cap can rise once the mapping is authoritative |

## Health check

```bash
everasync doctor
```

Confirms the token, tenant and organization reach the API. A 401 is the token;
a 404 is usually `base_url` pointing at the web app instead of the API — note
that `base_url` and `app_base_url` are **different hosts** on Gauzy Cloud
(`api.gauzy.co` vs `app.gauzy.co`).

## Ever Gauzy SSO is a different thing

This page is the **connector**: a service token that reads tasks out of Gauzy so
`"my last task"` resolves. It has nothing to do with **Ever Gauzy SSO**, which is
an *auth provider* letting a person signed in at `app.gauzy.co` sign in to the
Ever Async dashboard — different config block (`[auth.providers.oauth.gauzy]`),
different credential (an OAuth client, not an API token), different crate
(`auth-oauth`, not `connector-gauzy`).

A deployment can run either, both, or neither. →
[Ever Gauzy SSO](../integrations/gauzy-sso.md)

## Behaviour and limits

- **10 tasks per resolve.** The author's recent tail, not their backlog.
- **Task links need no `user_map` entry**, and are returned whatever the task's
  status.
- **6-second timeout**, counted as
  `ever_async_connector_calls_total{connector="gauzy",outcome="timeout"}`.
- **Read-only.** Ever Async never creates or transitions a Gauzy task.
- **Tolerant of payload drift.** Beyond `id` and `title` every field is
  optional, because the task shape varies across Gauzy versions; a missing
  `status` degrades to "open" rather than failing the parse.
