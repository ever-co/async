# Ever Gauzy ⇄ Ever Async integration contract

Two halves, two repos:

## 1. Ever Async side (this repo) — `connector-gauzy` ✅ MVP

`crates/plugins/connector-gauzy` implements `ConnectorPlugin` against the
Gauzy REST API. It resolves "my last task" / "the task" / task-ids into
links + status from the Gauzy workspace.

Config (`everasync.toml`):

```toml
[connectors.gauzy]
base_url = "https://api.gauzy.co"        # or a self-hosted Gauzy API
token_env = "GAUZY_API_TOKEN"            # Bearer token; value in env only
tenant_id = "..."                        # Gauzy tenant
organization_id = "..."                  # Gauzy organization
app_base_url = "https://app.gauzy.co"    # for building human task URLs

# chat user id → Gauzy employee id mapping (MVP: static; the Gauzy-side
# integration UI will manage this automatically later)
[connectors.gauzy.user_map]
U0123ABC = "gauzy-employee-uuid"
```

Behavior: for a `ResolveQuery`, map `author.id` through `user_map`; query the
author's most recently active open tasks; score by recency + keyword overlap
with the message; return `ContextItem { kind: Task, url, status, confidence }`.

## 2. Gauzy side (repo `ever-co/ever-gauzy`) — `integration-ever-async` 🔜 next

Follows Gauzy's standard integration plugin pair (like `integration-github` /
`integration-github-ui`):

- `packages/plugins/integration-ever-async` — NestJS plugin: stores the Ever
  Async server URL + issues/rotates the API token the connector uses;
  manages the user↔employee mapping; exposes integration settings CRUD.
- `packages/plugins/integration-ever-async-ui` — Angular UI under
  Integrations → Ever Async: connect wizard (paste Ever Async URL → verify),
  mapping table, per-project enable.

User story: register in Gauzy → Integrations → Ever Async → configure
connection → Ever Async starts bringing Gauzy context (tasks, projects) into
Slack/Discord exactly like it does from Jira/GitHub.

Auth for MVP: a Gauzy personal API token with read scope on tasks
(`Authorization: Bearer …` + `Tenant-Id` header). The Gauzy-side plugin will
replace hand-issued tokens with integration-scoped credentials.
