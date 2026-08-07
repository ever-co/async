---
sidebar_position: 4
title: Ever Gauzy SSO
description: How a user signed in at app.gauzy.co reaches their own Ever Async tenant — and why we do not copy the Plane handoff.
---

# Ever Gauzy SSO

Goal: someone signed in to **app.gauzy.co** clicks through to Ever Async and lands
in **their own tenant**, with no second password.

## What Gauzy actually offers (verified in source, 2026-08-07)

Two different things exist, and only one of them is a real integration surface:

| | What it is | Use it? |
|---|---|---|
| **OAuth 2.0 authorization-code server** at `/api/integration/ever-gauzy/oauth/*`, backed by an `oauth_clients` registry | A genuine, revocable, per-client OAuth server: `authorize` → consent → `code` → `token` | ✅ **yes** |
| **The Plane SSO handoff** (`?sso=<token>` → `POST /sso-exchange`) | The user's live Gauzy access token passed in a URL query string, verified by a **shared `JWT_SECRET`** | ❌ **no** |

Gauzy is **not** an OpenID Connect provider. There is no
`/.well-known/openid-configuration`, no `id_token`, no JWKS, and no token
introspection on the main API. Assume none of those exist when designing against it.

## Why we do not copy the Plane pattern

The Plane integration works, but its shape does not survive contact with a
third-party SaaS:

- **It requires sharing `JWT_SECRET`.** Gauzy signs access tokens with a single
  global HS256 secret. Verifying one locally means holding that secret — and
  anything holding it can *mint* Gauzy tokens for any user in any tenant. That is
  fine for a component Gauzy co-deploys; it is not something Ever Async should
  ever possess.
- **It puts a full-lifetime bearer token in a URL.** Query strings land in browser
  history, `Referer` headers, and every intermediary log. The token is not
  short-lived, not single-use, and carries no audience restriction.

Both are acceptable trade-offs inside Gauzy's own deployment boundary. Neither is
acceptable across one.

## And why not the Ever Teams pattern either

[Ever Teams](https://github.com/ever-co/ever-teams) is the closest analogue —
a genuinely separate app authenticating against Gauzy — and it proves the most
important point: **it needs no Gauzy secret at all.** Its entire Gauzy-facing
contract is two URLs (`GAUZY_API_SERVER_URL`, `NEXT_PUBLIC_GAUZY_API_SERVER_URL`).
No `JWT_SECRET`, no admin key, no registered client. That confirms a third party
can integrate cleanly, and it is strictly better than the Plane handoff.

But it is **not SSO**. Ever Teams is a *replacement login UI*: it collects the
password or magic code itself, on its own origin, and posts the credential to
Gauzy. A user already signed in at `app.gauzy.co` still logs in again from
scratch. Copying it would mean asking people to type their Gauzy password into
Ever Async — the credential-sharing antipattern OAuth exists to remove — and it
would leave Ever Async holding Gauzy's **full-scope access *and* refresh tokens**,
which Ever Teams keeps in cookies that are not `httpOnly`, not `Secure` and have
no `SameSite`. One XSS there yields a week-long Gauzy refresh token.

Gauzy's OAuth server gives the same secret-free property *plus* the things that
are missing: the user authenticates at `app.gauzy.co` (credentials never touch
us), an explicit consent step, a registered client identity, a single-use code
redeemed server-to-server, and per-app revocation.

## Two things worth taking from Ever Teams

1. **Its two-stage tenant selection is genuinely good, and we copy it.** Gauzy
   returns *all* of a user's workspaces at once, each with its own scoped token;
   the client redeems the chosen one at `POST /auth/signin.workspace`. Mid-session
   switching is `POST /auth/switch-workspace`. That maps directly onto our
   membership list and `POST /api/v1/auth/switch-tenant`.
2. **Never verify a Gauzy token locally — decode at most, delegate always.**
   Ever Teams gets this right: it only `jwtDecode`s (no signature check) to
   schedule refreshes, and lets Gauzy decide every authorization question.
   Copy the discipline. Do **not** copy the comment in its `proxy.ts` claiming
   "signature OK" from a decode result — that claim is simply false.

## What Ever Async does instead

Standard authorization-code flow against Gauzy's OAuth server, with the resulting
token treated as **opaque**:

1. Ever Async is registered once in Gauzy's `oauth_clients` (its own `clientId`,
   secret and `redirectUris`).
2. The user clicks *Sign in with Ever Gauzy* → redirect to
   `GET /api/integration/ever-gauzy/oauth/authorize?client_id=…&redirect_uri=…&response_type=code&state=…`.
3. Gauzy shows its consent screen and redirects back with `?code=…&state=…`.
4. Ever Async exchanges the code at `POST /api/integration/ever-gauzy/oauth/token`
   for an access token.
5. **Identity is resolved by calling Gauzy's API with that token**, not by
   verifying it locally. We never need the signing secret, and a revoked token
   stops working immediately instead of remaining valid until it expires.
6. The `tenantId` Gauzy reports maps to an Ever Async tenant: the first person
   through creates it, everyone after joins it.

The token is never persisted beyond the exchange, and never appears in a URL we
generate.

## Mapping Gauzy's model onto ours

Gauzy's shape is close enough to map cleanly:

| Gauzy | Ever Async |
|---|---|
| `Tenant` (root isolation boundary) | `Tenant` |
| `User` — belongs to exactly **one** tenant; the same email in two tenants is two rows | `Principal` + one `Membership` per tenant |
| `switch-workspace` → re-issues the whole token pair | `POST /api/v1/auth/switch-tenant` → re-issues the session |
| `Organization` (sub-scope inside a tenant) | not modelled yet — Ever Async scopes to tenant + chat workspace |

The switching semantics are worth calling out because we arrived at them
independently: **the token is the tenant**. Neither system keeps a server-side
"current tenant" pointer that a request parameter can move.

## One thing we deliberately do differently

Gauzy's `TenantAwareCrudService` injects `tenantId` into queries **only when a user
is present in the request context**; with no user it degrades to an *unfiltered*
query, and several call sites bypass it on purpose. That is a footgun that relies
on every author remembering.

Ever Async makes the tenant a **required parameter** of every scoped storage
method, so "no tenant" is not representable and cannot silently mean "all
tenants". Same intent, enforced by the type system instead of by discipline.
