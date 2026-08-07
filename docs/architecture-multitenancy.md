---
sidebar_position: 8
title: Multi-tenancy
description: How Ever Async runs as a SaaS and as a single-company self-hosted install from the same binary.
---

# Multi-tenancy

Ever Async runs in two shapes from **one binary**:

| | Self-hosted | SaaS (`app-async.ever.co`) |
|---|---|---|
| Tenants | exactly one, implicit | many, isolated |
| Auth | `local_trusted` (none) or token / local users | SSO — Slack, Discord, Gauzy, GitHub, Google |
| Storage | SQLite by default — Postgres if you want it | Postgres |
| Credentials | env vars at boot | per-tenant, captured at OAuth install, encrypted at rest |

A company self-hosting for itself sees none of the tenancy machinery: one implicit
tenant, no login wall, nothing to configure. That is not a compatibility shim — it
is the same code path with a tenant count of one.

## Why tenancy makes self-signup safe

Ever Async's API is writable: it changes per-channel policy and the team charter.
On a single-tenant install, a public signup form would let a stranger register and
then change *your* settings — which is why signup was deliberately refused before
tenancy existed.

With tenancy, a new signup lands in their **own empty tenant** and can only ever
reach their own rows. The isolation is what makes open registration correct rather
than reckless, so it must be enforced in the storage layer, not in the UI.

## The isolation boundary

`Tenant` is the root boundary. Everything user-visible hangs off it:

- policies (`tenant × channel × conversation`)
- the charter (**one per tenant**, not one global row)
- events, nudges, digest counters
- connected tools and their credentials
- chat workspaces (a Slack team, a Discord guild)

A `Principal` therefore carries the tenant it is acting in, plus the set of tenants
it *may* act in — a person can belong to several (contractor, agency, someone who
signed up personally and was later invited to a company).

## Two flows that are easy to confuse

"Sign in with Slack" and "Add to Slack" are **different OAuth flows** and Ever
Async needs both:

1. **Identity** (Slack OpenID Connect, Discord OAuth2 `identify`) — proves who the
   human is, so they can open the dashboard. Yields a user id and an email.
2. **Installation** (Slack OAuth v2 with bot scopes, Discord bot invite) — yields
   the **bot token** the channel plugin uses to read and post. Yields a workspace
   or guild id.

The installation is what binds a chat workspace to a tenant. The identity flow then
resolves a login to that tenant: someone signing in with Slack from team `T123`
lands in whichever tenant installed `T123`, with no tenant picker at all in the
common case.

Keeping them separate also keeps the failure modes separate — an expired bot token
breaks message handling but not login, and a revoked personal login does not
uninstall the bot.

## Credentials stop being environment variables

Self-hosted, every secret is an env var named by a `*_env` key, resolved at boot.
That model cannot survive multi-tenancy: tenant B's Slack token arrives at runtime
when they click *Add to Slack*, long after the process started, and must never be
visible to tenant A.

So SaaS mode stores per-tenant credentials encrypted at rest, and plugins are
instantiated **per tenant** rather than once globally. The plugin traits do not
change — only who constructs them, and when.

## Picking a database

Supported choices, one config line apart:

```toml
[storage]
driver = "sqlite"                  # default — one file, nothing to run
path   = "everasync.db"

# driver = "postgres"              # self-hosted or SaaS
# url_env = "EVERASYNC_DATABASE_URL"

# driver = "orm"                   # SQLite, Postgres or MySQL — the URL scheme picks
# url_env = "EVERASYNC_DATABASE_URL"
```

**SQLite is the default and stays that way for self-hosting.** It needs no server,
no backup story beyond copying a file, and for one company its single-writer
nature is a feature rather than a limit — it is what makes webhook de-duplication
and `/async off` trivially consistent.

**Self-hosters who want Postgres can have it.** Teams that already run Postgres,
want more than one replica, or want their existing backup and HA story to cover
Ever Async simply point `driver` at it. Nothing else changes.

**SaaS requires Postgres.** A single-writer file cannot back a horizontally
scaled deployment: two replicas on SQLite would each hold their own copy and
silently break de-duplication. That is the one place the choice is made for you.

The `Storage` trait is what makes this a configuration decision rather than a
fork — every backend implements the same interface, including the tenant column,
so no application code knows which one it is talking to.

**`driver = "orm"` is the same storage written once.** The SQLite and Postgres
backends are two hand-written copies of one schema, and two copies drift: the
Postgres one creates `idx_events_tenant_at` and `idx_pending_due`, the SQLite one
never got either. The SeaORM backend describes the tables in a single place, adds
MySQL as a build feature rather than a third backend, and replaces the ad-hoc
`CREATE TABLE IF NOT EXISTS` with versioned migrations.

It ships **beside** the hand-written backends rather than replacing them, and it
adopts an existing database in place instead of demanding a fresh one — including
a pre-tenancy `everasync.db`, whose rows all land in the default tenant. Both can
be pointed at the same file, so switching to it is reversible.

## Tenant switching

A principal with more than one tenant gets a switcher. Switching re-issues the
session bound to the new tenant rather than passing a tenant id from the client —
a client-supplied tenant id is an authorization bug waiting to happen, because any
caller could then simply ask for someone else's.
