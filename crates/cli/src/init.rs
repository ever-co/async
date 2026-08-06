//! `everasync init` — writes a fully commented starter config into the
//! current directory and prints the next steps.

use anyhow::{bail, Context};
use std::path::Path;

const CONFIG_FILE: &str = "everasync.toml";

/// Every section of the config, with defaults spelled out and every optional
/// plugin section present but commented. Secrets are always `*_env`
/// indirections — the file never holds a credential.
const TEMPLATE: &str = r#"# everasync.toml — Ever Async configuration.
#
# One file, no secrets: every credential is referenced indirectly through a
# `<key>_env = "VAR_NAME"` pair, and the value lives only in that environment
# variable. A section that is absent (or commented out) simply disables the
# corresponding plugin.

[server]
# Address the HTTP server binds. Webhooks arrive at POST /ingress/{channel}.
bind = "0.0.0.0:8100"

[storage]
# "sqlite" (default: one file, survives restarts) or "memory" (ephemeral).
driver = "sqlite"
path = "everasync.db"

[policy]
# Default per-conversation behavior; `/async` slash commands override it
# per conversation at runtime. The values below are the built-in defaults.
enabled = true
# "conservative" acts on textbook heuristic hits only; "balanced" adds LLM
# verdicts with confidence >= 0.8; "high" lowers that bar to 0.6.
sensitivity = "conservative"
# Grace period before a private nudge — the author can self-correct first.
nudge_delay_secs = 150
# Minimum connector confidence before context is posted publicly.
min_confidence = 0.7
# Suppress nudges inside this UTC window (start > end wraps midnight).
# quiet_hours = { start = "22:00", end = "07:00" }

[charter]
# The team's own async-communication rules; every nudge cites them, so the
# bot enforces YOUR norms. The three rules below are the built-in defaults —
# replace them with your workspace's charter.
rules = [
    "Give context immediately — explain what you need in the first message; link a document for anything complex.",
    "Tag the relevant people — untagged messages get missed in busy channels.",
    "If it has a link, include the link — the ticket, the PR, the doc, the conversation you are referring to.",
]

# ── LLM (optional) ───────────────────────────────────────────────────────
# Classifies the ambiguous middle and drafts rewrite suggestions. Without it
# the deterministic heuristics still run — zero tokens, microseconds.
# [llm]
# provider = "anthropic"
# model = "claude-opus-5"
# api_key_env = "ANTHROPIC_API_KEY"

# ── Channels ─────────────────────────────────────────────────────────────
# [channels.slack]
# # Slack app config:
# #   Event Subscriptions -> https://<your-host>/ingress/slack/events
# #   /async slash command -> https://<your-host>/ingress/slack/commands
# signing_secret_env = "SLACK_SIGNING_SECRET"
# bot_token_env = "SLACK_BOT_TOKEN"

# [channels.discord]
# # Discord bot: point the gateway/webhook relay at
# #   https://<your-host>/ingress/discord
# bot_token_env = "DISCORD_BOT_TOKEN"

# ── Connectors ───────────────────────────────────────────────────────────
# [connectors.github]
# token_env = "GITHUB_TOKEN"
# # Default org for resolving bare "the PR" / #123 references.
# org = "your-org"

# [connectors.jira]
# base_url = "https://your-team.atlassian.net"
# email = "bot@your-team.com"
# api_token_env = "JIRA_API_TOKEN"

# [connectors.gauzy]
# base_url = "https://api.gauzy.co"          # or a self-hosted Gauzy API
# token_env = "GAUZY_API_TOKEN"              # Bearer token; value in env only
# tenant_id = "..."                          # Gauzy tenant
# organization_id = "..."                    # Gauzy organization
# app_base_url = "https://app.gauzy.co"      # for building human task URLs
#
# # chat user id -> Gauzy employee id mapping (static for the MVP; the
# # Gauzy-side integration UI will manage this automatically later).
# [connectors.gauzy.user_map]
# U0123ABC = "gauzy-employee-uuid"

# ── Notifications (optional) ─────────────────────────────────────────────
# Out-of-band delivery for weekly digests and nudge fallbacks.
# [notify.novu]
# api_key_env = "NOVU_API_KEY"
"#;

/// Write the template, refusing to clobber an existing file unless `--force`.
pub fn run(force: bool) -> anyhow::Result<()> {
    let path = Path::new(CONFIG_FILE);
    if path.exists() && !force {
        bail!("`{CONFIG_FILE}` already exists — pass --force to overwrite it");
    }
    std::fs::write(path, TEMPLATE).with_context(|| format!("writing `{CONFIG_FILE}`"))?;

    println!("Wrote {CONFIG_FILE}");
    println!();
    println!("Next steps:");
    println!("  1. Uncomment the sections you need and export the *_env environment");
    println!("     variables they reference — secrets never live in the file.");
    println!("  2. Start the server:  everasync serve");
    println!("  3. Point your platform webhooks at it, e.g. Slack Event Subscriptions");
    println!("     -> https://<your-host>/ingress/slack/events");
    Ok(())
}
