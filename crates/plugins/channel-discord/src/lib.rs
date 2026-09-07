//! # ever-async-channel-discord
//!
//! Discord channel plugin for Ever Async — the bot half of the integration.
//! (Discord *SSO* is a separate thing entirely and already exists: it signs
//! people into the dashboard and lives in `auth-oauth`. This crate is what
//! reads and posts.)
//!
//! Ingress: the **Interactions** endpoint, gated by Discord's Ed25519 request
//! signature over the RAW body before anything is parsed. Egress: the REST API
//! at `https://discord.com/api/v10` with `Authorization: Bot <token>`.
//!
//! Secrets (`bot_token`, and the interaction tokens embedded in callback URLs)
//! are never logged. The application's *public* key is not a secret — Discord
//! prints it in the developer portal — so it may live in the config file.
//!
//! ## Setup
//!
//! ```toml
//! [channels.discord]
//! # Developer portal → your application → General Information.
//! public_key = "c7e4a1…"          # 64 hex characters; or public_key_env
//! bot_token_env = "DISCORD_BOT_TOKEN"
//! ```
//!
//! Point **Interactions Endpoint URL** at `https://<your-host>/ingress/discord`
//! (`/ingress/discord/interactions` also works), and register one guild or
//! global command named `async`. Discord validates the URL by posting a signed
//! `PING` before it will save it — see [`ChannelPlugin::ingest`] below.
//!
//! ## 🛑 Gateway messages are OUT OF SCOPE, and that is a real limitation
//!
//! **Discord does not deliver ordinary channel messages by webhook.** The
//! Interactions endpoint only ever receives things a user aimed at this bot:
//! slash commands, button presses, modal submits. Everything else — the
//! ordinary conversation Ever Async exists to watch and classify — arrives
//! **only over a Gateway WebSocket connection**.
//!
//! So on Discord today: `/async` works, buttons work, the bot posts and DMs.
//! **Message classification and nudging do not run at all**, because no
//! message ever reaches [`ChannelPlugin::ingest`]. On Slack they do.
//!
//! Closing that gap needs a Gateway client, which is a genuinely different
//! shape of software and is deliberately NOT half-built here:
//!
//! - **The privileged MESSAGE CONTENT intent.** Without it Discord delivers
//!   message events with `content` blanked out — useless to a classifier. It
//!   is switched on per-application in the developer portal, and once a bot is
//!   in **100 or more servers it must be verified and the intent explicitly
//!   approved by Discord**, with a written justification. A self-hosted
//!   install under that threshold can just enable it.
//! - **A persistent, stateful connection.** Identify, heartbeat, resume after
//!   a disconnect, and shard past 2500 guilds. That fits badly with a
//!   stateless HTTP ingress path and worse with more than one replica: every
//!   replica would open its own connection and classify every message N times,
//!   so it needs a single-holder election or a dedicated gateway process.
//!
//! ### The seam
//!
//! A Gateway client belongs behind this same plugin id, as a background task
//! that turns `MESSAGE_CREATE`/`MESSAGE_UPDATE` frames into
//! [`ever_async_core::InboundEvent`]s and hands them to the pipeline — the
//! same normalized shape the `events` module already produces for
//! interactions. Nothing above the plugin boundary changes, and nothing in
//! this crate needs restructuring to accept it. Egress (the `api` module) is
//! already complete and would be reused as-is.
//!
//! The pipeline returns JSON PONG, private command responses, and deferred
//! button acknowledgements. Managed ingress additionally checks the saved
//! application and guild identity before dispatching any work.

mod api;
mod events;
mod verify;

use std::time::Duration;

use ed25519_dalek::VerifyingKey;
use ever_async_core::async_trait;
use ever_async_core::chrono::Utc;
use ever_async_core::{
    section_secret, section_str, AsyncError, ChannelAction, ChannelPlugin, IngressOutcome,
    IngressRequest, PluginInfo, PluginKind, PluginSection, Result,
};

/// Discord's current REST API version. Pinned deliberately: an unversioned
/// base silently follows Discord's default and would change shape underneath
/// a running deployment.
const DEFAULT_API_BASE: &str = "https://discord.com/api/v10";
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

/// Discord implementation of [`ChannelPlugin`].
pub struct DiscordChannel {
    /// The application's Ed25519 public key, decoded once at startup so a
    /// typo fails the boot instead of every interaction.
    public_key: VerifyingKey,
    /// Bot token, used as `Authorization: Bot <token>`. Never logged.
    bot_token: String,
    /// REST root without a trailing slash.
    api_base: String,
    http: reqwest::Client,
}

impl DiscordChannel {
    /// Build from the `[channels.discord]` config section.
    ///
    /// Required: the application's Ed25519 **public key** — as `public_key`
    /// (it is public, so unlike a token it may sit in the file) or as
    /// `public_key_env` for operators who keep all platform config in the
    /// environment — and `bot_token_env`, which is env-var indirection because
    /// a bot token IS a secret.
    ///
    /// Optional: `api_base`, so tests can point the plugin at a local server.
    ///
    /// The public key is mandatory on purpose. Without it no signature can be
    /// checked, and an unverified interactions endpoint is an open relay for
    /// anyone who guesses the URL — so this refuses to start rather than
    /// degrade into accepting anything.
    pub fn from_config(section: &PluginSection) -> Result<Self> {
        let public_key = match section_str(section, "public_key") {
            Some(key) if !key.trim().is_empty() => key,
            // Only fall through to env indirection when it was actually asked
            // for, so a named-but-unset variable keeps saying exactly that
            // instead of being flattened into "you forgot the key".
            _ if section.contains_key("public_key_env") => section_secret(section, "public_key")?,
            _ => {
                return Err(AsyncError::Config(
                    "discord: set `public_key` (64 hex characters from the developer portal) \
                     or `public_key_env`"
                        .into(),
                ))
            }
        };
        let bot_token = section_secret(section, "bot_token")?;
        Self::from_credentials(
            &public_key,
            &bot_token,
            section_str(section, "api_base").as_deref(),
        )
    }

    /// Build one stored connection without mutating process environment.
    pub fn from_credentials(
        public_key: &str,
        bot_token: &str,
        api_base: Option<&str>,
    ) -> Result<Self> {
        let public_key = verify::parse_public_key(public_key)?;
        if bot_token.trim().is_empty() {
            return Err(AsyncError::Config("discord: bot token is required".into()));
        }
        let api_base = api_base
            .unwrap_or(DEFAULT_API_BASE)
            .trim_end_matches('/')
            .to_string();
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| AsyncError::Config(format!("discord: build HTTP client: {e}")))?;
        Ok(Self {
            public_key,
            bot_token: bot_token.to_string(),
            api_base,
            http,
        })
    }

    /// Verify both the token's application and its access to the chosen guild.
    pub async fn connection_identity(&self, guild_id: &str) -> Result<serde_json::Value> {
        if guild_id.is_empty()
            || guild_id.len() > 30
            || !guild_id.bytes().all(|c| c.is_ascii_digit())
        {
            return Err(AsyncError::Config(
                "discord: guild_id must be a numeric Discord server ID".into(),
            ));
        }
        let application = self
            .call(reqwest::Method::GET, "/oauth2/applications/@me", None)
            .await?;
        let guild = self
            .call(reqwest::Method::GET, &format!("/guilds/{guild_id}"), None)
            .await?;
        if guild.get("id").and_then(|v| v.as_str()) != Some(guild_id) {
            return Err(AsyncError::Verification(
                "discord: returned guild does not match".into(),
            ));
        }
        Ok(application)
    }

    /// Signature gate applied to every interaction delivery.
    ///
    /// Discord signs `timestamp || raw_body` with the application's Ed25519
    /// key and **probes this endpoint with deliberately bad signatures**: an
    /// endpoint that answers one of those with a 2xx gets disabled. Every
    /// failure is an [`AsyncError::Verification`], which the server renders as
    /// 401, and nothing is parsed until this returns `Ok`.
    fn verify_request(&self, req: &IngressRequest) -> Result<()> {
        let signature = req
            .headers
            .get("x-signature-ed25519")
            .ok_or_else(|| AsyncError::Verification("missing X-Signature-Ed25519 header".into()))?;
        let timestamp = req.headers.get("x-signature-timestamp").ok_or_else(|| {
            AsyncError::Verification("missing X-Signature-Timestamp header".into())
        })?;
        verify::check_timestamp(timestamp, Utc::now().timestamp())?;
        verify::verify_signature(&self.public_key, timestamp, &req.body, signature)
    }

    /// Test-only constructor: a deterministic key pair and a local API base,
    /// bypassing env-var indirection and the config section.
    #[cfg(test)]
    fn for_test(api_base: &str) -> Self {
        Self {
            public_key: tests::signing_key().verifying_key(),
            bot_token: "not-a-real-token".to_string(),
            api_base: api_base.trim_end_matches('/').to_string(),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .expect("build test HTTP client"),
        }
    }
}

#[async_trait]
impl ChannelPlugin for DiscordChannel {
    fn info(&self) -> PluginInfo {
        PluginInfo::new(
            "discord",
            "Discord",
            env!("CARGO_PKG_VERSION"),
            PluginKind::Channel,
        )
    }

    /// Verify, then normalize, one Interactions delivery.
    ///
    /// Discord has a single Interactions Endpoint URL, so both the bare
    /// `/ingress/discord` and the `/interactions` suffix are accepted — an
    /// operator should not have to guess which one this build wants. Any other
    /// path is ignored WITHOUT verification, exactly as on Slack: it is not
    /// traffic this plugin claims.
    async fn ingest(&self, req: IngressRequest) -> Result<IngressOutcome> {
        match req.path.as_str() {
            "" | "/" | "/interactions" => {
                self.verify_request(&req)?;
                events::parse_interaction(&req.body, &self.api_base)
            }
            other => {
                tracing::debug!(path = other, "discord: ignoring unknown ingress path");
                Ok(IngressOutcome::Ignored)
            }
        }
    }

    async fn act(&self, action: &ChannelAction) -> Result<()> {
        self.perform(action).await
    }

    /// Can we reach Discord with this bot token? `GET /users/@me` is the
    /// cheapest call that answers exactly that.
    async fn health(&self) -> Result<()> {
        self.call(reqwest::Method::GET, "/users/@me", None)
            .await
            .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use ever_async_core::bytes::Bytes;
    use ever_async_core::toml;
    use std::collections::HashMap;

    /// A fixed seed rather than an RNG: the key pair is built the way
    /// Discord's is (from 32 secret bytes) and a failure is reproducible.
    pub(super) fn signing_key() -> SigningKey {
        SigningKey::from_bytes(&[42u8; 32])
    }

    /// A request signed exactly as Discord signs one: over `timestamp || body`.
    fn signed(path: &str, body: &str) -> IngressRequest {
        signed_with(path, body, false, false)
    }

    fn signed_with(
        path: &str,
        body: &str,
        tamper_signature: bool,
        tamper_body: bool,
    ) -> IngressRequest {
        let timestamp = Utc::now().timestamp().to_string();
        let mut message = timestamp.as_bytes().to_vec();
        message.extend_from_slice(body.as_bytes());
        let mut signature = hex::encode(signing_key().sign(&message).to_bytes());
        if tamper_signature {
            // Flip the last nibble to something it is NOT. Popping and pushing
            // a fixed digit silently does nothing when the signature already
            // ends in that digit — a 1-in-16 flake.
            let mut raw = signature.into_bytes();
            if let Some(last) = raw.last_mut() {
                *last = if *last == b'0' { b'1' } else { b'0' };
            }
            signature = String::from_utf8(raw).expect("hex stays ASCII");
        }
        let sent = if tamper_body {
            // Same signature, one byte of payload changed — the attack the
            // signature exists to stop.
            body.replacen("\"type\"", "\"Type\"", 1)
        } else {
            body.to_string()
        };

        let mut headers = HashMap::new();
        headers.insert("x-signature-ed25519".to_string(), signature);
        headers.insert("x-signature-timestamp".to_string(), timestamp);
        headers.insert("content-type".to_string(), "application/json".to_string());
        IngressRequest {
            path: path.to_string(),
            headers,
            body: Bytes::from(sent),
        }
    }

    const PING: &str = r#"{"type":1,"id":"1","application_id":"2","token":"t"}"#;

    const BUTTON_PRESS: &str = r#"{
        "type": 3,
        "id": "846462639134605312",
        "application_id": "290926444748734465",
        "token": "interaction-token",
        "guild_id": "290926798626357250",
        "channel_id": "345626669114982402",
        "member": {"user": {"id": "53908232506183680", "username": "steve", "global_name": "Steve"}},
        "data": {"component_type": 2, "custom_id": "post_rewrite:{\"t\":\"1122\",\"r\":\"ctx\"}"}
    }"#;

    const SLASH_COMMAND: &str = r#"{
        "type": 2,
        "id": "9",
        "application_id": "290926444748734465",
        "token": "cmd-token",
        "guild_id": "G1",
        "channel_id": "C1",
        "member": {"user": {"id": "U1", "username": "steve"}},
        "data": {"name": "async", "type": 1,
                 "options": [{"name": "args", "type": 3, "value": "sensitivity high"}]}
    }"#;

    fn discord() -> DiscordChannel {
        // A closed port: reaching the network during ingest would be a bug.
        DiscordChannel::for_test("http://127.0.0.1:1")
    }

    #[tokio::test]
    async fn identity_is_the_registry_id_the_pipeline_routes_on() {
        let info = discord().info();
        assert_eq!(info.id, "discord");
        assert_eq!(info.kind, PluginKind::Channel);
    }

    #[tokio::test]
    async fn a_signed_ping_answers_with_the_exact_pong() {
        let outcome = discord()
            .ingest(signed("/interactions", PING))
            .await
            .unwrap();
        match outcome {
            // Discord refuses to save an endpoint that answers a PING with
            // anything but this, byte for byte.
            IngressOutcome::Challenge(body) => assert_eq!(body, r#"{"type":1}"#),
            other => panic!("expected Challenge, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_bare_ingress_path_is_accepted_too() {
        // Discord has ONE Interactions Endpoint URL; an operator may have
        // configured it with or without the suffix.
        for path in ["", "/", "/interactions"] {
            let outcome = discord().ingest(signed(path, PING)).await.unwrap();
            assert!(
                matches!(outcome, IngressOutcome::Challenge(_)),
                "path {path:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_signed_button_press_becomes_an_interaction() {
        match discord()
            .ingest(signed("/interactions", BUTTON_PRESS))
            .await
            .unwrap()
        {
            IngressOutcome::Interaction(interaction) => {
                assert_eq!(interaction.channel, "discord");
                assert_eq!(interaction.workspace, "290926798626357250");
                assert_eq!(interaction.conversation, "345626669114982402");
                assert_eq!(interaction.user.id, "53908232506183680");
                assert_eq!(interaction.user.display_name, "Steve");
                // The shape the nudge-button pipeline already consumes.
                assert_eq!(interaction.action_id, "post_rewrite");
                assert_eq!(interaction.value, r#"{"t":"1122","r":"ctx"}"#);
                assert_eq!(
                    interaction.response_url.as_deref(),
                    Some("http://127.0.0.1:1/webhooks/290926444748734465/interaction-token")
                );
            }
            other => panic!("expected Interaction, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_signed_async_command_becomes_a_command() {
        match discord()
            .ingest(signed("/interactions", SLASH_COMMAND))
            .await
            .unwrap()
        {
            IngressOutcome::Command(command) => {
                assert_eq!(command.channel, "discord");
                assert_eq!(command.workspace, "G1");
                assert_eq!(command.conversation, "C1");
                assert_eq!(command.user.id, "U1");
                // Identical to what `/async sensitivity high` sends on Slack.
                assert_eq!(command.text, "sensitivity high");
            }
            other => panic!("expected Command, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_tampered_signature_is_rejected_before_parsing() {
        let err = discord()
            .ingest(signed_with("/interactions", PING, true, false))
            .await
            .expect_err("a bad signature must fail");
        assert!(matches!(err, AsyncError::Verification(_)), "{err:?}");
    }

    #[tokio::test]
    async fn a_tampered_body_is_rejected_before_parsing() {
        let err = discord()
            .ingest(signed_with("/interactions", PING, false, true))
            .await
            .expect_err("a body the signature does not cover must fail");
        assert!(matches!(err, AsyncError::Verification(_)), "{err:?}");
    }

    #[tokio::test]
    async fn an_unsigned_request_is_rejected() {
        // Discord probes exactly this. Answering it with 200 gets the
        // endpoint disabled.
        let bare = IngressRequest {
            path: "/interactions".to_string(),
            headers: HashMap::new(),
            body: Bytes::from_static(br#"{"type":1}"#),
        };
        let err = discord()
            .ingest(bare)
            .await
            .expect_err("no signature must fail");
        assert!(matches!(err, AsyncError::Verification(_)), "{err:?}");

        // A timestamp without a signature is no better.
        let mut headers = HashMap::new();
        headers.insert(
            "x-signature-timestamp".to_string(),
            Utc::now().timestamp().to_string(),
        );
        let err = discord()
            .ingest(IngressRequest {
                path: "/interactions".to_string(),
                headers,
                body: Bytes::from_static(br#"{"type":1}"#),
            })
            .await
            .expect_err("no signature must fail");
        assert!(matches!(err, AsyncError::Verification(_)), "{err:?}");
    }

    #[tokio::test]
    async fn an_unclaimed_path_is_ignored_without_verification() {
        let req = IngressRequest {
            path: "/events".to_string(),
            headers: HashMap::new(),
            body: Bytes::from_static(b"{}"),
        };
        assert!(matches!(
            discord().ingest(req).await.unwrap(),
            IngressOutcome::Ignored
        ));
    }

    #[test]
    fn a_config_without_a_public_key_refuses_to_build() {
        // No key means no verification means an open relay — this must fail
        // at startup, not degrade at runtime.
        let section: PluginSection = toml::from_str("bot_token_env = \"NOPE\"").unwrap();
        assert!(matches!(
            DiscordChannel::from_config(&section),
            Err(AsyncError::Config(_))
        ));
    }

    #[test]
    fn a_malformed_public_key_refuses_to_build() {
        let section: PluginSection =
            toml::from_str("public_key = \"not-hex\"\nbot_token_env = \"NOPE\"").unwrap();
        assert!(matches!(
            DiscordChannel::from_config(&section),
            Err(AsyncError::Config(_))
        ));
    }

    #[test]
    fn a_valid_public_key_still_requires_a_bot_token() {
        let key = hex::encode(signing_key().verifying_key().to_bytes());
        let section: PluginSection = toml::from_str(&format!("public_key = \"{key}\"")).unwrap();
        // `bot_token_env` is absent: egress could never work, so this is a
        // config error rather than a half-live channel.
        assert!(matches!(
            DiscordChannel::from_config(&section),
            Err(AsyncError::Config(_))
        ));
    }
}
