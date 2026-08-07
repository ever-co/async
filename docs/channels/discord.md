---
sidebar_position: 2
title: Discord
description: Status — stub. What exists today, the implementation roadmap, and the dependency decision that gates it.
---

# Discord

:::caution Status: stub — not a working channel
The Discord plugin **ingests nothing and refuses to act**. It exists to prove
that `ChannelPlugin` is genuinely platform-agnostic — registering it next to
Slack shows channels are swappable — and to hold the roadmap in the place
somebody looking for it will find it.

It is documented here so you know exactly what it is *not*: shipping a channel
that silently accepts unverified webhooks would be worse than shipping nothing.
For a working channel today, use [Slack](./slack.md).
:::

## What exists

`crates/plugins/channel-discord` implements `ChannelPlugin` with:

- **`from_config`** — accepts an optional `bot_token_env`, so a config written
  now survives the upgrade to a real implementation without an edit.
- **`ingest`** — returns nothing usable.
- **`act`** — returns an error rather than pretending a message was delivered.

```toml
[channels.discord]
# Optional today. When the key IS present it must resolve — a named-but-unset
# environment variable is a real config error, not a tolerable absence.
bot_token_env = "DISCORD_BOT_TOKEN"
```

A section that is absent leaves the plugin unregistered entirely.

## Why it is not finished: the Ed25519 problem

Discord signs its interaction webhooks with **Ed25519**, verified against the
application's public key over `timestamp || body`
(`X-Signature-Ed25519` + `X-Signature-Timestamp`).

Ever Async's workspace carries `hmac` and `sha2` — enough for Slack's
HMAC-SHA256 scheme, not enough for Ed25519. Adding a signature crate is a
dependency decision for the owner, not something a channel plugin gets to make
on its own, so:

> **No new external dependencies until then: signature checking waits for an
> approved dependency decision instead of shipping unverified ingress.**

An ingress path that skips verification is an open relay for anyone who guesses
the URL. The stub is the honest state.

## Roadmap

### 1. Interactions endpoint (primary ingress)

Discord pushes interactions to a configured HTTPS endpoint; it mounts under
`POST /ingress/discord`. Every request must be Ed25519-verified, and failures
must map to `AsyncError::Verification` per the trait contract. `PING` (type 1)
is answered with `PONG` through `IngressOutcome::Challenge` carrying the JSON
echo body — structurally the same handshake as Slack's `url_verification`.

### 2. Gateway (the harder half)

This is the real gap. **Ordinary channel messages — the events the classifier
actually needs — only arrive over the Gateway websocket**, not the interactions
webhook. That requires:

- the privileged **message content intent**, which needs Discord's approval
  once a bot passes 100 servers, and
- a persistent websocket connection, which fits badly with a stateless HTTP
  ingress path and with running more than one replica.

So the interactions endpoint lands first (slash commands, buttons — the
`/async` equivalent), and message classification follows behind the same plugin
id.

### 3. Outbound

`act()` maps `ChannelAction` onto the REST API:

| Action | Discord call |
| --- | --- |
| `Ephemeral` / `EphemeralWithButtons` | interaction response with the ephemeral flag (`64`) |
| `ThreadReply` | `POST /channels/{id}/messages` with a `message_reference` |
| `Post` | `POST /channels/{id}/messages` |
| `DirectMessage` | `POST /users/@me/channels` → message create |
| `Replace` | edit the original interaction response |

Note the ephemeral flag: [the private-nudge rule](../concepts/private-nudge.md)
holds on Discord exactly as it does on Slack. A Discord implementation that
posted nudges publicly would not be accepted.

## What this stub proves

Everything above the plugin boundary is already platform-agnostic. The pipeline
classifies an `InboundEvent` and emits a `ChannelAction`; it has never seen a
Slack payload and will never see a Discord one. Writing this channel means
writing an ingest function and an act function — no core change, no pipeline
change.

That is the same on-ramp any new channel takes. See
[Architecture → Writing a plugin](../architecture.md#writing-a-channelplugin).
