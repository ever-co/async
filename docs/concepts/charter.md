---
sidebar_position: 3
title: The charter
description: The team's own async-communication rules. Every nudge cites them, so Ever Async enforces your norms instead of its opinions.
---

# The charter

The **charter** is your team's written async-communication rules. Ever Async
cites it in every nudge, posts it when it is invited to a channel, and returns
it from `/async charter`.

The point is authority. *"Your message was unclear"* is a machine's opinion.
*"Our charter says: if it has a link, include the link"* is the team holding
itself to something it already agreed to. Same nudge, completely different
reception.

## The defaults

Ship with these three and change them later — they are the rules the product
was designed around:

```toml
[charter]
rules = [
    "Give context immediately — explain what you need in the first message; link a document for anything complex.",
    "Tag the relevant people — untagged messages get missed in busy channels.",
    "If it has a link, include the link — the ticket, the PR, the doc, the conversation you are referring to.",
]
```

Each rule maps to something the classifier can actually detect:

| Rule | Detected as |
| --- | --- |
| Give context immediately | `Missing::Details` — naked greeting, contentless help plea |
| Tag the relevant people | `Missing::Recipients` — asks for action, mentions nobody |
| If it has a link, include the link | `Missing::Link { artifact }` — a vague reference with no URL |

That correspondence is the design constraint on a good charter: **write rules a
reader could check.** "Be considerate" cannot be nudged; "link the ticket" can.

## Writing your own

Replace the array with your team's actual rules. Keep them short — they are
quoted inside an ephemeral message, not read as a policy document.

```toml
[charter]
rules = [
    "Lead with the ask. First line says what you need and by when.",
    "Link the artifact — PR, ticket, doc, dashboard. No 'the thing from yesterday'.",
    "Name a person. @here is not a recipient.",
    "If it needs a call, propose two slots instead of asking for availability.",
]
```

Rules are rendered as a bullet list wherever they appear:

```
• Lead with the ask. First line says what you need and by when.
• Link the artifact — PR, ticket, doc, dashboard. No 'the thing from yesterday'.
…
```

## Where the charter shows up

**On join.** When Ever Async is invited to a conversation it posts the charter
publicly, once. Members learn the rules the bot will cite *before* it ever
nudges anyone — nobody's first contact with the tool should be being corrected
by it.

**In every nudge.** The rules travel with the reason, so the author sees which
agreement the message missed.

**In the AI prompt.** The charter is passed to the [AI provider](../ai/index.md)
on both `classify` and `suggest_rewrite`. This is what makes the AI layer
team-specific: it is not judging against a generic idea of good writing, it is
judging against your rules. Change the charter and the model's verdicts change
with it.

**On demand.**

```
/async charter
```

Replies privately with the charter currently in force.

## Config default vs. stored override

There are two layers, and the stored one wins:

```mermaid
flowchart LR
    A["[charter] in everasync.toml"] -->|"default"| C{"charter in force"}
    B["charter saved at runtime<br/>(storage: settings)"] -->|"overrides"| C
```

- `[charter]` in `everasync.toml` is the **default** — what a fresh install
  cites.
- A charter saved at runtime is stored in the database and takes precedence
  from then on, for every conversation.

The pipeline reads the stored charter on every nudge, so an edit applies
immediately without a restart. If the lookup fails for any reason, it falls
back to the configured default and logs a warning — a broken read never
silences a nudge.

:::note Editing at runtime
`GET /api/v1/charter` returns the rules in force. The dashboard writes through
`Pipeline::set_charter`; there is no `PUT /api/v1/charter` route in the current
server — the read endpoint and the config file are the two supported paths
today.
:::

## One charter per deployment

The charter is workspace-wide, not per-channel. Two teams that genuinely need
different rules should run two deployments — the charter is what the whole
product cites, and per-channel charters would turn every nudge into a question
of *which* rules applied.

Per-channel *behaviour* is a different thing, and that is what
[policy](./policy.md) is for: on/off, sensitivity, delay and quiet hours are
all per conversation.
