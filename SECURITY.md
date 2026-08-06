# Security Policy

## Reporting a vulnerability

Email **security@ever.co**.

**Do not open a public GitHub issue for security vulnerabilities.** Public
issues are indexed instantly; a webhook-facing service processing team
communication deserves a private disclosure window.

Include what you can: affected component (crate/endpoint), reproduction steps,
and impact. You will get an acknowledgment, and a fix or mitigation plan before
any public disclosure is coordinated with you.

## Supported versions

Ever Async is pre-1.0. Security fixes land on the latest **`develop`** and are
promoted to **`main`** — older commits and tags are not patched. Self-hosters
should track `main`.

## Scope notes

- Signature verification on `/ingress/*` (Slack request signing, etc.) is a
  security boundary — bypasses are always in scope.
- Secrets are environment-only by design (`*_env` indirection in
  `everasync.toml`); any code path that logs or persists a secret value is a
  vulnerability, report it.
