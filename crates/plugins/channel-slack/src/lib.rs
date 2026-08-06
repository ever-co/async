//! Slack channel plugin for Ever Async.
//!
//! Ingress: the Events API (`/events`) and slash commands (`/commands`), both
//! gated by Slack's `v0` request-signing scheme before any parsing happens.
//! Egress: `chat.postEphemeral` (private nudges), `chat.postMessage` (thread
//! replies), and `conversations.open` + DM fallback.
//!
//! Secrets (`signing_secret`, `bot_token`) come exclusively from
//! [`ever_async_core::section_secret`] env indirection and are never logged.

mod api;
mod events;
mod verify;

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
}

impl SlackChannel {
    /// Build from the `[channels.slack]` config section.
    ///
    /// Required keys: `signing_secret_env` and `bot_token_env` — env-var
    /// indirection; the TOML never holds a secret value. Optional:
    /// `api_base`, so tests can point the plugin at a mock server.
    pub fn from_config(section: &PluginSection) -> Result<Self> {
        let signing_secret = section_secret(section, "signing_secret")?;
        let bot_token = section_secret(section, "bot_token")?;
        let api_base = section_str(section, "api_base")
            .unwrap_or_else(|| DEFAULT_API_BASE.to_string())
            .trim_end_matches('/')
            .to_string();
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .map_err(|e| AsyncError::Config(format!("slack: build HTTP client: {e}")))?;
        Ok(Self {
            signing_secret,
            bot_token,
            api_base,
            http,
        })
    }

    /// Signature gate applied to every ingress request. Slack signs Events
    /// API deliveries and slash commands with the same scheme.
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
}

#[async_trait]
impl ChannelPlugin for SlackChannel {
    fn info(&self) -> PluginInfo {
        PluginInfo {
            id: "slack".to_string(),
            name: "Slack".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            kind: PluginKind::Channel,
        }
    }

    async fn ingest(&self, req: IngressRequest) -> Result<IngressOutcome> {
        match req.path.as_str() {
            "/events" => {
                self.verify_request(&req)?;
                events::parse_events(&req.body)
            }
            "/commands" => {
                self.verify_request(&req)?;
                events::parse_command(&req.body)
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
