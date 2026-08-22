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
# Address the HTTP server binds. Webhooks arrive at POST /ingress/{channel};
# Prometheus scrapes GET /metrics; the dashboard talks to /api/v1.
bind = "0.0.0.0:8100"
# Public base URL, when Ever Async needs to link back to itself.
# public_url = "https://async.your-team.com"

[storage]
# One of four drivers:
#   "sqlite"   (default) one file, survives restarts, a single writer — which
#              makes webhook de-duplication trivially correct and limits the
#              deployment to ONE replica.
#   "postgres" several replicas share one database. What SaaS runs, and what
#              any self-host that wants more than one pod needs.
#   "orm"      the same storage over SeaORM, which serves SQLite, Postgres AND
#              MySQL from one implementation with versioned migrations. Give it
#              `path` for SQLite or `url_env` for a server; the URL scheme
#              chooses. It adopts an existing everasync.db in place.
#   "memory"   ephemeral: conversations, policies and the charter are lost on
#              restart. For trying it out and for tests.
# Anything else refuses to start rather than quietly falling back.
driver = "sqlite"
# Database file — driver = "sqlite" and "orm" only.
path = "everasync.db"

# Postgres. Comment out the two lines above before uncommenting these — TOML
# allows one `driver`. The connection string carries a password, so — like
# every other credential here — the file only names the variable holding it:
#   export EVERASYNC_DATABASE_URL="postgresql://everasync:…@postgres:5432/everasync"
# The schema is created on first start.
# driver = "postgres"
# url_env = "EVERASYNC_DATABASE_URL"
# pool_size = 16                            # connections; default 16

# SeaORM. One driver id for all three databases — the URL scheme picks:
#   sqlite:   postgres:   mysql:
# With `path` and no `url_env` it opens the same everasync.db the "sqlite"
# driver does, migrating it in place, so switching is one word and reversible.
#   export EVERASYNC_DATABASE_URL="postgresql://everasync:…@postgres:5432/everasync"
# driver = "orm"
# url_env = "EVERASYNC_DATABASE_URL"        # omit to use `path` above (SQLite)
# pool_size = 16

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
# Resolve the links the author already posted, not just prose references
# ("the PR"): the platform preview shows a title, Ever Async shows whether it
# is approved, blocked, or waiting on someone.
unfurl_links = true
# Suppress nudges inside this UTC window (start > end wraps midnight).
# quiet_hours = { start = "22:00", end = "07:00" }

[nudges]
# Pending nudges are persisted, and `everasync serve` re-arms them at startup —
# a restart no longer drops the queue. This is the one thing that behaviour
# needs bounding: how late a nudge may be and still be worth sending.
#
# A nudge that came due while this process was down has no waiting left to do,
# so it would otherwise fire the instant storage answers. After a 30-second
# rolling deploy that is exactly right. After a two-hour outage it is a pile of
# nudges about messages nobody is reading any more, delivered all at once — the
# single most annoying thing this bot could do. Anything overdue by more than
# this is dropped at boot instead, and counted in
# `ever_async_nudges_stale_dropped_total`.
#
# 900s = 15 minutes: six times the default grace period and longer than any
# ordinary restart, far shorter than an outage. Set 0 to deliver nothing that
# fell due while the process was stopped.
max_overdue_secs = 900

[charter]
# The team's own async-communication rules; every nudge cites them, so the
# bot enforces YOUR norms. The three rules below are the built-in defaults —
# replace them with your workspace's charter. The dashboard can edit this at
# runtime, and a charter saved there wins over this file.
rules = [
    "Give context immediately — explain what you need in the first message; link a document for anything complex.",
    "Tag the relevant people — untagged messages get missed in busy channels.",
    "If it has a link, include the link — the ticket, the PR, the doc, the conversation you are referring to.",
]

# ── LLM (optional) ───────────────────────────────────────────────────────
# Classifies the ambiguous middle and drafts rewrite suggestions. Without it
# the deterministic heuristics still run — zero tokens, microseconds.
#
# `provider` answers first; each entry of `fallback` is tried, in order, only
# when the one before it errors (rate limit, outage, spend cap). A local
# Ollama makes a good last resort: it keeps the feature alive with no key and
# no data leaving the network.
# [llm]
# provider = "openrouter"
# fallback = ["ollama"]

# Every provider named above needs its own section below, and the section key
# must be one of the ids this binary ships (`everasync doctor` lists them).
# Sections for providers you do not name are ignored, so leaving several
# configured is harmless — handy for switching primaries without re-entering
# keys.

# [llm.providers.openai]
# api_key_env = "OPENAI_API_KEY"
# model = "gpt-5-mini"                      # set explicitly; the default is a
#                                           # cheap fast classification model
# api_base = "https://api.openai.com/v1"    # or an Azure OpenAI deployment URL
# organization = "org-..."                  # only when the key spans several
# max_tokens = 512

# [llm.providers.openrouter]
# # One key, hundreds of models, and a live catalog behind the dashboard's
# # model picker (GET /api/v1/llm/models).
# api_key_env = "OPENROUTER_API_KEY"
# model = "anthropic/claude-sonnet-5"
# # Pin which upstreams may serve the model, in preference order. Omit the key
# # entirely to let OpenRouter route: an EMPTY list means "no provider is
# # acceptable", not "any".
# provider_order = ["anthropic", "google-vertex"]
# allow_fallbacks = true
# site_url = "https://your-team.com"        # attribution, sent as HTTP-Referer
# app_name = "Ever Async"                   # attribution, sent as X-Title
# max_tokens = 512

# [llm.providers.anthropic]
# api_key_env = "ANTHROPIC_API_KEY"
# model = "claude-haiku-4-5-20251001"
# max_tokens = 512

# [llm.providers.gemini]
# api_key_env = "GEMINI_API_KEY"
# model = "gemini-2.5-flash"
# max_tokens = 512

# [llm.providers.grok]
# api_key_env = "XAI_API_KEY"
# model = "grok-4"
# max_tokens = 512

# [llm.providers.ollama]
# # Fully local: no key required, nothing leaves the network. A bare section
# # with nothing in it is already a complete configuration.
# model = "llama3.1:8b"
# api_base = "http://localhost:11434/v1"
# max_tokens = 512
# # Only when a reverse proxy in front of Ollama demands a bearer token.
# # api_key_env = "OLLAMA_API_KEY"

# [llm.providers.compat]
# # Any other OpenAI-compatible endpoint — Groq, DeepSeek, Mistral, Together,
# # vLLM, LM Studio. `api_base` is required. `id` only relabels the provider in
# # the dashboard and in metrics; the section key stays `compat`, and that is
# # what `[llm] provider` / `fallback` refer to.
# api_base = "https://api.groq.com/openai/v1"
# id = "groq"
# model = "llama-3.3-70b-versatile"
# api_key_env = "GROQ_API_KEY"
# max_tokens = 512

# ── Digest (optional) ────────────────────────────────────────────────────
# The value-proof loop: what Ever Async did over the reporting window,
# delivered on a schedule. Also sendable on demand from the dashboard
# (POST /api/v1/digest/send).
[digest]
enabled = false
# How often to deliver; 168 hours = weekly.
interval_hours = 168
# Reporting window in days.
days = 7
# Channel plugin used to DM the recipients below.
# channel = "slack"
# recipients = ["U0123ABC"]
# Also hand the digest to every configured notify provider.
notify = false

# ── Auth (optional, OFF by default) ──────────────────────────────────────
# Ever Async ships unauthenticated on purpose. The common self-hosted case is
# a private network behind a VPN, where a login wall is friction that buys
# nothing — so the default mode is `local_trusted`: no credential is asked
# for, and every caller is treated as a local board principal.
#
# The moment this port is reachable from anywhere else, that default is wrong.
# `/api/v1` is WRITABLE — disabling the bot in a channel and rewriting the
# team charter are both one unauthenticated request away. Set
# mode = "authenticated", name a provider, and give it a section below.
# `everasync doctor` warns when auth is off and the bind is not loopback.
#
# [auth]
# mode = "authenticated"        # or "local_trusted" (the default: no login)
# provider = "token"            # required when mode = "authenticated";
#                               # one of: token, local, oauth

# Static API tokens — for machines: CI jobs, probes, anyone with `curl`. No
# user database, no sessions, no login form. Mint an entry with
#   everasync auth token --user ci --role operator
# and put the printed `user:role:secret` line in the variable named here.
# Roles are ordinal: viewer < operator < board. An optional 4th field
# (`:T0123|T0456`) limits a token to those workspaces; omit it for all.
# [auth.providers.token]
# tokens_env = "EVERASYNC_API_TOKENS"

# Local users — for people: an email and an Argon2id password, exchanged at
# POST /api/v1/auth/login for a session token, which is what the dashboard's
# login form uses. Mint an entry with
#   everasync auth hash --user alice@example.com --role board
# which prompts for the password without echoing it and prints
# `email:role:$argon2id$…`. The password itself is never stored anywhere.
# Sessions live in memory, so a restart logs everyone out.
# [auth.providers.local]
# users_env = "EVERASYNC_USERS"
# session_ttl_secs = 604800                 # 7 days; clamped to 300..=2592000

# Single sign-on — for people who already have an account somewhere. The
# browser is redirected to Slack, Discord, GitHub, Google or Ever Gauzy, comes
# back with a verified email, and gets a session. Nothing to mint, no passwords
# to store. A Slack login also reports which workspace it came from — and an
# Ever Gauzy login its tenantId — which is how either resolves to the right
# tenant with no picker in the way.
# Full walkthrough (redirect URIs, scopes, every failure message):
#   https://docs-async.ever.co/sso-setup
# [auth.providers.oauth]
# # The public origin of THIS deployment. Every callback URL is built from it:
# #     <base_url>/api/v1/auth/oauth/<provider>/callback
# # Register exactly that URL in each provider's developer console — Slack and
# # Google refuse a redirect that was not registered, which is the point.
# base_url = "https://async.your-team.com"
# session_ttl_secs = 604800                 # 7 days; clamped to 300..=2592000
# # Optional: restrict the buttons to a subset of the sections below. Leave it
# # out and everything configured below is offered.
# # enabled = ["slack", "google"]
#
# # ── WHO IS ALLOWED TO SIGN IN — decide this deliberately ──────────────
# # With NO `allowed_domains`, ANY account at these providers can complete a
# # login: everyone on earth with a Google account, not just your colleagues.
# # That is not a misconfiguration, it is what a public identity provider is,
# # and which answer is right depends on the deployment:
# #   • Public SaaS — an empty list is CORRECT. A stranger who signs up lands
# #     in their own new, empty tenant and can reach nothing but their own
# #     rows. Open registration is the product.
# #   • Private / single-tenant self-host — an empty list is WRONG. Every
# #     successful login joins the one tenant that already holds your charter,
# #     your channel policies and your history. Set the list.
# # Matching is on the whole domain after the `@`: `your-team.com` admits
# # neither `mail.your-team.com` nor `notyour-team.com`.
# allowed_domains = ["your-team.com"]
#
# # One section per identity provider — each is switched on by having a
# # section, and off again with `enabled = false` inside it (which keeps the
# # credentials). Client secrets live in the environment, never here.
#
# [auth.providers.oauth.slack]
# # The only provider that reports a workspace id, so a Slack login maps
# # straight to the tenant that installed that workspace.
# client_id = "1234567890.1234567890"
# client_secret_env = "EVERASYNC_SLACK_CLIENT_SECRET"
#
# [auth.providers.oauth.google]
# client_id = "1234567890-abcdef.apps.googleusercontent.com"
# client_secret_env = "EVERASYNC_GOOGLE_CLIENT_SECRET"
#
# [auth.providers.oauth.github]
# client_id = "Iv1.0123456789abcdef"
# client_secret_env = "EVERASYNC_GITHUB_CLIENT_SECRET"
#
# [auth.providers.oauth.discord]
# client_id = "0123456789012345678"
# client_secret_env = "EVERASYNC_DISCORD_CLIENT_SECRET"
#
# [auth.providers.oauth.gauzy]
# # Ever Gauzy is the ONLY section that also takes a `base_url`, because it is
# # the only one of the five that is software you can deploy yourself. The other
# # four have one deployment each, so a base_url on them is a startup error.
# # Register the client once with POST /api/oauth/clients on your Gauzy.
# base_url = "https://api.gauzy.co"       # optional — this is the default
# client_id = "gauzy_..."
# client_secret_env = "EVERASYNC_GAUZY_CLIENT_SECRET"
# # NOTE: there is deliberately NO key here for a token-signing secret. Gauzy
# # signs every token in every tenant with one global HS256 secret, so Ever Async
# # never holds one and never verifies a token locally — it asks Gauzy who the
# # caller is. A section naming `jwt_secret`, `signing_key` or `token_secret`
# # fails at startup with an explanation rather than being ignored.

# ── Channels ─────────────────────────────────────────────────────────────
# [channels.slack]
# # Slack app config:
# #   Event Subscriptions -> https://<your-host>/ingress/slack/events
# #   /async slash command -> https://<your-host>/ingress/slack/commands
# #   Interactivity        -> https://<your-host>/ingress/slack/interactions
# signing_secret_env = "SLACK_SIGNING_SECRET"
# bot_token_env = "SLACK_BOT_TOKEN"

# [channels.discord]
# # Discord app config (developer portal -> your application):
# #   Interactions Endpoint URL -> https://<your-host>/ingress/discord
# #   plus a registered command named "async"
# # The public key is public (General Information) and may live in this file;
# # use public_key_env instead if you keep all platform config in the env.
# public_key = "0123456789abcdef...."   # 64 hex characters
# bot_token_env = "DISCORD_BOT_TOKEN"
# # NOTE: Discord delivers ordinary channel messages ONLY over the Gateway
# # websocket, which this plugin does not open. /async, buttons and outbound
# # posts work; message classification does not. See docs/channels/discord.md.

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
    println!("  2. If this host is reachable from anywhere but your own network, turn on");
    println!("     the [auth] block — the default asks for no credential at all.");
    println!("  3. Check the wiring:   everasync doctor");
    println!("  4. Start the server:   everasync serve");
    println!("  5. Point your platform webhooks at it, e.g. Slack Event Subscriptions");
    println!("     -> https://<your-host>/ingress/slack/events");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::TEMPLATE;
    use ever_async_core::AppConfig;

    /// The first thing `init` hands a new operator has to load. A stray
    /// bracket in a comment block would only surface on their first
    /// `everasync serve`.
    #[test]
    fn the_template_is_a_config_this_binary_can_load() {
        let config = AppConfig::from_toml(TEMPLATE).expect("the init template should parse");

        // Everything optional is off, exactly as the comments promise: a fresh
        // file runs with no credentials, no LLM and no plugins.
        assert_eq!(config.storage.driver, "sqlite");
        assert_eq!(config.storage.path, "everasync.db");
        assert!(config.storage.url_env.is_none());
        assert!(!config.auth.mode.requires_authentication());
        assert!(config.auth.provider.is_none());
        assert!(config.llm.chain().is_empty());
        assert!(config.channels.is_empty() && config.connectors.is_empty());
        assert!(!config.digest.enabled);
        // The template spells the staleness cutoff out rather than relying on
        // the serde default, so the number an operator tunes is visible in the
        // file they were handed — and it must agree with that default.
        assert_eq!(config.nudges.max_overdue_secs, 900);
        assert_eq!(
            config.nudges.max_overdue_secs,
            ever_async_core::NudgeConfig::default().max_overdue_secs,
            "the template must not ship a different cutoff from the built-in default"
        );
    }

    /// Every alternative the template offers has to be one the binary
    /// actually recognizes — the file is where operators learn the vocabulary.
    #[test]
    fn the_template_documents_every_driver_and_auth_provider() {
        for driver in ["\"sqlite\"", "\"postgres\"", "\"orm\"", "\"memory\""] {
            assert!(TEMPLATE.contains(driver), "no `{driver}` driver documented");
        }
        for section in [
            "[auth.providers.oauth.slack]",
            "[auth.providers.oauth.discord]",
            "[auth.providers.oauth.github]",
            "[auth.providers.oauth.google]",
        ] {
            assert!(TEMPLATE.contains(section), "no `{section}` example");
        }
        // Secrets are named, never written.
        assert!(TEMPLATE.contains("client_secret_env"));
        assert!(TEMPLATE.contains("url_env"));
    }
}
