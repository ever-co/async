# Slack channel setup

Ever Async receives Slack events at `POST /ingress/slack/events` and the
`/async` slash command at `POST /ingress/slack/commands`. Slack requires both
URLs to be **HTTPS** and publicly reachable — put a reverse proxy or tunnel in
front of the server (see [docs/self-hosting.md](../self-hosting.md)).

Replace `YOUR-HOST` below with your public hostname.

## 1. Create the Slack app

Go to [api.slack.com/apps](https://api.slack.com/apps) → **Create New App** →
**From a manifest**, pick your workspace, and paste:

```yaml
display_information:
  name: EverAsync
  description: The context layer for async work — auto-context and private nudges.
  background_color: "#1a1d29"
features:
  bot_user:
    display_name: EverAsync
    always_online: true
  slash_commands:
    - command: /async
      url: https://YOUR-HOST/ingress/slack/commands
      description: Control Ever Async in this conversation
      usage_hint: "status | on | off | sensitivity <level> | delay <secs> | charter | digest"
      should_escape: false
oauth_config:
  scopes:
    bot:
      - chat:write
      - commands
      - channels:history
      - groups:history
      - users:read
settings:
  event_subscriptions:
    request_url: https://YOUR-HOST/ingress/slack/events
    bot_events:
      - message.channels
      - message.groups
  # Interactivity stays off for the MVP — nudges are plain ephemeral
  # messages, not interactive components.
  interactivity:
    is_enabled: false
  org_deploy_enabled: false
  socket_mode_enabled: false
  token_rotation_enabled: false
```

Scope map: `chat:write` (thread cards, ephemeral nudges), `commands`
(`/async`), `channels:history` + `groups:history` (message events in public and
private channels the bot is invited to), `users:read` (author display names).

When Slack validates `request_url`, it sends a `url_verification` challenge —
the server must already be running at that URL; Ever Async echoes the challenge
automatically.

## 2. Install and collect credentials

1. **Install App** → *Install to Workspace* → authorize.
2. Copy the **Signing Secret** from *Settings → Basic Information*.
3. Copy the **Bot User OAuth Token** (`xoxb-…`) from *Features → OAuth &
   Permissions*.
4. Put both into the environment (or `.env` — see
   [`.env.example`](../../.env.example)):

   ```bash
   SLACK_SIGNING_SECRET=...
   SLACK_BOT_TOKEN=xoxb-...
   ```

5. Reference them from `everasync.toml` — the config names the variables, the
   environment holds the values, secrets never touch the file:

   ```toml
   [channels.slack]
   signing_secret_env = "SLACK_SIGNING_SECRET"
   bot_token_env = "SLACK_BOT_TOKEN"
   ```

## 3. Invite the bot and confirm

1. In each channel you want covered: `/invite @EverAsync`. Ever Async is
   per-channel opt-in — it only sees channels the bot is a member of.
2. Run `/async status` in that channel. A reply with the current policy
   (enabled, sensitivity, nudge delay) confirms the full round trip: HTTPS
   ingress, signature verification, and the bot token.

> **Note:** ephemeral nudges can only be delivered in channels the bot is a
> member of. No invite → no message events, no nudges, no context cards.

## Troubleshooting

| Symptom | Likely cause |
|---|---|
| Manifest URL validation fails | Server not reachable over HTTPS at `request_url`, or a proxy strips the request body (signature check needs the raw body) |
| `/async` says "dispatch_failed" | Slash command URL wrong, or server returned non-200 |
| Events arrive but are rejected | `SLACK_SIGNING_SECRET` mismatch — verification failures are deliberate hard errors |
| No nudges in a channel | Bot not invited, policy `off`, or quiet hours active (`/async status`) |
