//! # ever-async-channel-discord
//!
//! Discord channel STUB. It exists to prove the [`ChannelPlugin`] surface is
//! platform-agnostic — registering it next to Slack shows channels are
//! swappable — and to hold the implementation roadmap. It ingests nothing
//! and refuses to act rather than pretend Discord support exists.
//!
//! ## Implementation plan
//!
//! 1. **Interactions endpoint (primary ingress).** Discord pushes
//!    interactions to a configured HTTPS endpoint; mount it under
//!    `POST /ingress/discord`. Every request MUST be verified with the
//!    application's Ed25519 public key (`X-Signature-Ed25519` +
//!    `X-Signature-Timestamp` headers, signature over `timestamp || body`);
//!    failures map to [`AsyncError::Verification`] per the trait contract.
//!    `PING` (type 1) is answered with `PONG` via
//!    [`IngressOutcome::Challenge`] carrying the JSON echo body.
//! 2. **Gateway alternative.** Ordinary channel messages (the events the
//!    classifier actually needs, not just slash commands) only arrive over
//!    the Gateway websocket, which requires the privileged message-content
//!    intent and a persistent connection — a poor fit for the stateless
//!    ingress path, so it lands later behind this same plugin id.
//! 3. **Outbound.** `act()` maps [`ChannelAction`] onto the REST API:
//!    `Ephemeral` → interaction response with the ephemeral flag (64),
//!    `ThreadReply` → `POST /channels/{id}/messages` with a
//!    `message_reference`, `DirectMessage` → `POST /users/@me/channels`
//!    followed by a message create.
//!
//! No new external dependencies may be added until then: Ed25519
//! verification is not expressible with the workspace's `hmac`/`sha2`
//! crates, so signature checking waits for an owner-approved dependency
//! decision instead of shipping unverified ingress.

use ever_async_core::{
    async_trait, section_secret, AsyncError, ChannelAction, ChannelPlugin, IngressOutcome,
    IngressRequest, PluginInfo, PluginKind, PluginSection, Result,
};

/// Discord channel stub. Accepts (but does not use) a bot token so real
/// configs survive the upgrade to a full implementation.
pub struct DiscordChannel {
    /// Resolved via `bot_token_env`; stored for the future implementation,
    /// never logged.
    bot_token: Option<String>,
}

impl DiscordChannel {
    /// Build from the `[channels.discord]` config section.
    ///
    /// `bot_token_env` is optional for the stub. When the key is present it
    /// must resolve — a named-but-unset environment variable is a real
    /// config error, not a tolerable absence.
    pub fn from_config(section: &PluginSection) -> Result<Self> {
        let bot_token = if section.contains_key("bot_token_env") {
            Some(section_secret(section, "bot_token")?)
        } else {
            None
        };
        Ok(Self { bot_token })
    }

    /// Whether a bot token was configured (never exposes the value).
    pub fn has_token(&self) -> bool {
        self.bot_token.is_some()
    }
}

#[async_trait]
impl ChannelPlugin for DiscordChannel {
    fn info(&self) -> PluginInfo {
        PluginInfo {
            id: "discord".to_string(),
            name: "Discord".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            kind: PluginKind::Channel,
        }
    }

    /// Stub: nothing is verified or parsed, so every request is [`IngressOutcome::Ignored`].
    /// The real implementation MUST verify Ed25519 signatures first (see crate docs).
    async fn ingest(&self, _req: IngressRequest) -> Result<IngressOutcome> {
        Ok(IngressOutcome::Ignored)
    }

    async fn act(&self, _action: &ChannelAction) -> Result<()> {
        Err(AsyncError::Channel(
            "discord channel is a stub — see crate docs".into(),
        ))
    }

    async fn health(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::bytes::Bytes;
    use std::collections::HashMap;

    fn stub() -> DiscordChannel {
        DiscordChannel::from_config(&PluginSection::new()).expect("empty section is valid")
    }

    #[tokio::test]
    async fn stub_identity_and_ignored_ingress() {
        let channel = stub();
        assert_eq!(channel.info().id, "discord");
        assert_eq!(channel.info().kind, PluginKind::Channel);
        assert!(!channel.has_token());

        let req = IngressRequest {
            path: "/interactions".to_string(),
            headers: HashMap::new(),
            body: Bytes::from_static(b"{\"type\":1}"),
        };
        let outcome = channel.ingest(req).await.expect("stub ingest never fails");
        assert!(matches!(outcome, IngressOutcome::Ignored));

        assert!(channel.health().await.is_ok());
        let act = channel
            .act(&ChannelAction::DirectMessage {
                user: "u1".into(),
                text: "hi".into(),
            })
            .await;
        assert!(matches!(act, Err(AsyncError::Channel(_))));
    }
}
