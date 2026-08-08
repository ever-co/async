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

## Accepted advisories

Advisories we have assessed and are deliberately not acting on, so the next
person does not repeat the investigation. Re-check when a fix ships.

### `image-size` ≤ 2.0.2 — DoS in the ICNS / JXL / HEIF parsers (2 × HIGH)

**No fix exists.** `2.0.2` is the latest published version (April 2025); there
is no patched release to move to, and it arrives transitively through
Docusaurus, so it cannot be dropped without dropping the docs site.

Not exploitable here, for two independent reasons:

1. **It is build-time only.** The docs image is `nginx` serving pre-rendered
   static HTML — `image-size` never ships and never runs in production.
2. **The vulnerable parsers are unreachable.** The bug is an infinite loop when
   parsing a malformed ICNS, JXL or HEIF file. The build only reads images from
   this repository, and it contains **none of those formats** (4 SVGs). Placing
   a malicious one requires commit access, at which point an attacker has
   strictly better options than stalling a docs build.

Re-evaluate if a fixed version is published, or if the docs ever accept images
from outside the repository — user-supplied images would make reason 2 false.
