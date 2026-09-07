//! Slack channel plugin for Ever Async.
//!
//! Ingress: the Events API (`/events`), slash commands (`/commands`), and
//! Block Kit interactivity (`/interactions`) — all three gated by Slack's
//! `v0` request-signing scheme over the RAW body, before any parsing happens.
//! Egress: `chat.postEphemeral` (private nudges, with or without buttons),
//! `chat.postMessage` (thread replies and channel posts), `conversations.open`
//! + DM fallback, and `response_url` webhooks that replace a clicked nudge.
//!
//! Secrets (`signing_secret`, `bot_token`) come exclusively from
//! [`ever_async_core::section_secret`] env indirection and are never logged;
//! neither is a `response_url`, whose path embeds a one-time token.

mod api;
mod events;
mod verify;

use std::sync::OnceLock;
use std::time::Duration;

use ever_async_core::async_trait;
use ever_async_core::chrono::Utc;
use ever_async_core::{
    section_secret, section_str, AsyncError, ChannelAction, ChannelPlugin, IngressOutcome,
    IngressRequest, PluginInfo, PluginKind, PluginSection, Result,
};

const DEFAULT_API_BASE: &str = "https://slack.com/api";
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

/// Slack implementation of [`ChannelPlugin`].
pub struct SlackChannel {
    signing_secret: String,
    bot_token: String,
    /// Web API root without a trailing slash ("https://slack.com/api").
    api_base: String,
    http: reqwest::Client,
    /// Our own bot user id, needed to tell our channel joins from everyone
    /// else's. Resolved lazily via `auth.test` and cached for the process
    /// lifetime — the id of a token never changes under it.
    bot_user_id: OnceLock<String>,
}

impl SlackChannel {
    /// Build from the `[channels.slack]` config section.
    ///
    /// Required keys: `signing_secret_env` and `bot_token_env` — env-var
    /// indirection; the TOML never holds a secret value. Optional: `api_base`,
    /// so tests can point the plugin at a mock server, and `bot_user_id`,
    /// which pre-seeds the cache and skips the `auth.test` round trip.
    pub fn from_config(section: &PluginSection) -> Result<Self> {
        let signing_secret = section_secret(section, "signing_secret")?;
        let bot_token = section_secret(section, "bot_token")?;
        Self::from_credentials(
            &signing_secret,
            &bot_token,
            section_str(section, "api_base").as_deref(),
            section_str(section, "bot_user_id").as_deref(),
        )
    }

    /// Credentials belong to one immutable connection, not process globals.
    pub fn from_credentials(
        signing_secret: &str,
        bot_token: &str,
        api_base: Option<&str>,
        bot_user_id: Option<&str>,
    ) -> Result<Self> {
        if signing_secret.trim().is_empty() || bot_token.trim().is_empty() {
            return Err(AsyncError::Config(
                "slack: signing secret and bot token are required".into(),
            ));
        }
        let api_base = api_base
            .unwrap_or(DEFAULT_API_BASE)
            .trim_end_matches('/')
            .to_string();
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| AsyncError::Config(format!("slack: build HTTP client: {e}")))?;
        let seeded_bot_user_id = bot_user_id;
        let bot_user_id = OnceLock::new();
        if let Some(id) = seeded_bot_user_id.filter(|id| !id.is_empty()) {
            // Infallible: nothing else can have set it yet.
            let _ = bot_user_id.set(id.to_string());
        }
        Ok(Self {
            signing_secret: signing_secret.to_string(),
            bot_token: bot_token.to_string(),
            api_base,
            http,
            bot_user_id,
        })
    }

    /// Authoritative workspace and bot identity from the supplied bot token.
    pub async fn connection_identity(&self) -> Result<serde_json::Value> {
        self.call("auth.test", serde_json::json!({})).await
    }

    /// Signature gate applied to every ingress request. Slack signs Events
    /// API deliveries, slash commands, and interactivity payloads with the
    /// same scheme, always over the raw undecoded body.
    fn verify_request(&self, req: &IngressRequest) -> Result<()> {
        let timestamp = req
            .headers
            .get("x-slack-request-timestamp")
            .ok_or_else(|| {
                AsyncError::Verification("missing X-Slack-Request-Timestamp header".into())
            })?;
        let signature = req
            .headers
            .get("x-slack-signature")
            .ok_or_else(|| AsyncError::Verification("missing X-Slack-Signature header".into()))?;
        verify::check_timestamp(timestamp, Utc::now().timestamp())?;
        verify::verify_signature(&self.signing_secret, timestamp, &req.body, signature)
    }

    /// Our own bot user id, from cache or `auth.test`.
    ///
    /// `None` when Slack cannot be reached: callers degrade instead of
    /// failing, because an unattributable join is not worth dropping an
    /// otherwise healthy ingress request over.
    async fn bot_user_id(&self) -> Option<String> {
        if let Some(id) = self.bot_user_id.get() {
            return Some(id.clone());
        }
        match self.call("auth.test", serde_json::json!({})).await {
            Ok(body) => match body.get("user_id").and_then(|v| v.as_str()) {
                Some(id) => {
                    // A concurrent resolver may have won the race; the id is
                    // the same either way, so the loser's value is dropped.
                    let _ = self.bot_user_id.set(id.to_string());
                    Some(id.to_string())
                }
                None => {
                    tracing::warn!("slack auth.test: response carried no user_id");
                    None
                }
            },
            Err(error) => {
                tracing::warn!(
                    %error,
                    "slack: auth.test failed; falling back to bot_id to detect our own joins"
                );
                None
            }
        }
    }

    /// Second look at an events body the message path ignored: a
    /// `member_joined_channel` naming our own user is the one lifecycle event
    /// Ever Async answers (with the charter).
    async fn detect_join(&self, body: &[u8]) -> Result<IngressOutcome> {
        let Some(join) = events::parse_member_joined(body)? else {
            return Ok(IngressOutcome::Ignored);
        };
        let bot_user_id = self.bot_user_id().await;
        Ok(events::join_outcome(&join, bot_user_id.as_deref()))
    }

    /// Test-only constructor: bypasses env-var indirection and the config
    /// section so tests can aim the plugin at a local server.
    #[cfg(test)]
    fn for_test(signing_secret: &str, api_base: &str) -> Self {
        Self {
            signing_secret: signing_secret.to_string(),
            bot_token: "xoxb-not-a-real-token".to_string(),
            api_base: api_base.trim_end_matches('/').to_string(),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .expect("build test HTTP client"),
            bot_user_id: OnceLock::new(),
        }
    }
}

#[async_trait]
impl ChannelPlugin for SlackChannel {
    fn info(&self) -> PluginInfo {
        PluginInfo::new(
            "slack",
            "Slack",
            env!("CARGO_PKG_VERSION"),
            PluginKind::Channel,
        )
    }

    async fn ingest(&self, req: IngressRequest) -> Result<IngressOutcome> {
        match req.path.as_str() {
            "/events" => {
                self.verify_request(&req)?;
                match events::parse_events(&req.body)? {
                    // The message path ignores every lifecycle event; among
                    // those, only our own channel join needs an answer, and
                    // recognizing it needs a lookup no parser can do.
                    IngressOutcome::Ignored => self.detect_join(&req.body).await,
                    outcome => Ok(outcome),
                }
            }
            "/commands" => {
                self.verify_request(&req)?;
                events::parse_command(&req.body)
            }
            "/interactions" => {
                self.verify_request(&req)?;
                events::parse_interaction(&req.body)
            }
            other => {
                tracing::debug!(path = other, "slack: ignoring unknown ingress path");
                Ok(IngressOutcome::Ignored)
            }
        }
    }

    async fn act(&self, action: &ChannelAction) -> Result<()> {
        self.perform(action).await
    }

    async fn health(&self) -> Result<()> {
        self.call("auth.test", serde_json::json!({}))
            .await
            .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::bytes::Bytes;
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    use std::collections::HashMap;

    const SECRET: &str = "8f742231b10e8888abcd99yyyzzz85a5";

    const INTERACTION_JSON: &str = r#"{
        "type": "block_actions",
        "user": {"id":"U061F7AUR","username":"steve","name":"steve"},
        "team": {"id":"T024BE7LD"},
        "channel": {"id":"C0123456"},
        "response_url": "https://hooks.slack.com/actions/T024BE7LD/1234/abcd",
        "actions": [{"type":"button","action_id":"post_rewrite","value":"payload"}]
    }"#;

    /// A signed `/interactions` request, exactly as Slack sends one.
    fn signed_interaction(tamper: bool) -> IngressRequest {
        let body = format!("payload={}", urlencoding::encode(INTERACTION_JSON));
        let timestamp = Utc::now().timestamp().to_string();
        let mut mac =
            Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).expect("hmac takes any key length");
        mac.update(format!("v0:{timestamp}:{body}").as_bytes());
        let mut signature = format!("v0={}", hex::encode(mac.finalize().into_bytes()));
        if tamper {
            // Flip the last nibble to something it is NOT. Popping and pushing
            // a fixed digit silently does nothing when the signature already
            // ends in that digit — which made this test pass a valid signature
            // to `ingest` and fail, at random, one run in sixteen.
            let mut raw = signature.into_bytes();
            if let Some(last) = raw.last_mut() {
                *last = if *last == b'0' { b'1' } else { b'0' };
            }
            signature = String::from_utf8(raw).expect("hex stays ASCII");
        }
        let mut headers = HashMap::new();
        headers.insert("x-slack-request-timestamp".to_string(), timestamp);
        headers.insert("x-slack-signature".to_string(), signature);
        headers.insert(
            "content-type".to_string(),
            "application/x-www-form-urlencoded".to_string(),
        );
        IngressRequest {
            path: "/interactions".to_string(),
            headers,
            body: Bytes::from(body),
        }
    }

    #[tokio::test]
    async fn a_signed_interaction_becomes_an_interaction_outcome() {
        let slack = SlackChannel::for_test(SECRET, "http://127.0.0.1:1");
        match slack.ingest(signed_interaction(false)).await.unwrap() {
            IngressOutcome::Interaction(interaction) => {
                assert_eq!(interaction.channel, "slack");
                assert_eq!(interaction.workspace, "T024BE7LD");
                assert_eq!(interaction.conversation, "C0123456");
                assert_eq!(interaction.user.id, "U061F7AUR");
                assert_eq!(interaction.action_id, "post_rewrite");
                assert_eq!(interaction.value, "payload");
                assert_eq!(
                    interaction.response_url.as_deref(),
                    Some("https://hooks.slack.com/actions/T024BE7LD/1234/abcd")
                );
            }
            other => panic!("expected Interaction, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_tampered_interaction_signature_is_rejected_before_parsing() {
        let slack = SlackChannel::for_test(SECRET, "http://127.0.0.1:1");
        let err = slack
            .ingest(signed_interaction(true))
            .await
            .expect_err("tampered signature must fail");
        assert!(matches!(err, AsyncError::Verification(_)), "{err:?}");
    }

    #[tokio::test]
    async fn a_human_join_is_ignored_without_reaching_slack() {
        // api_base points at a closed port: reaching it would be a bug, and
        // the unresolved bot id must still leave a human join Ignored.
        let slack = SlackChannel::for_test(SECRET, "http://127.0.0.1:1");
        let body = br#"{
            "type": "event_callback",
            "team_id": "T1",
            "event": {"type":"member_joined_channel","user":"U061F7AUR","channel":"C1"}
        }"#;
        assert!(matches!(
            slack.detect_join(body).await.unwrap(),
            IngressOutcome::Ignored
        ));
    }

    #[tokio::test]
    async fn a_seeded_bot_user_id_turns_our_own_join_into_joined() {
        let slack = SlackChannel::for_test(SECRET, "http://127.0.0.1:1");
        slack
            .bot_user_id
            .set("U0BOTSELF".to_string())
            .expect("cache starts empty");
        let body = br#"{
            "type": "event_callback",
            "team_id": "T024BE7LD",
            "event": {"type":"member_joined_channel","user":"U0BOTSELF","channel":"C0123456"}
        }"#;
        match slack.detect_join(body).await.unwrap() {
            IngressOutcome::Joined(join) => {
                assert_eq!(join.channel, "slack");
                assert_eq!(join.workspace, "T024BE7LD");
                assert_eq!(join.conversation, "C0123456");
            }
            other => panic!("expected Joined, got {other:?}"),
        }
    }
}
