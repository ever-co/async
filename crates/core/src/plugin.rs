//! Plugin traits — the entire extension surface of Ever Async.
//!
//! Four kinds of plugin, all object-safe, all swappable:
//! - [`ChannelPlugin`]  — moves messages in/out of a platform (Slack, Discord, ...)
//! - [`ConnectorPlugin`] — resolves references into context (GitHub, Jira, Gauzy, ...)
//! - [`LlmProvider`]     — classification + rewrite suggestions (Anthropic, ...)
//! - [`NotifyProvider`]  — out-of-band delivery (Novu, email, ...)
//!
//! Plugins depend ONLY on `ever-async-core`. The core never depends on a plugin.

use async_trait::async_trait;
use bytes::Bytes;
use std::collections::HashMap;

use crate::charter::Charter;
use crate::classify::Classification;
use crate::context::{ContextItem, ResolveQuery};
use crate::error::Result;
use crate::event::{InboundEvent, SlashCommand};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    Channel,
    Connector,
    Llm,
    Notify,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PluginInfo {
    /// Registry id, stable and lowercase ("slack", "github", "anthropic").
    pub id: String,
    pub name: String,
    pub version: String,
    pub kind: PluginKind,
}

/// A raw inbound HTTP request handed to a channel plugin for verification
/// and parsing (`POST /ingress/{channel_id}`).
#[derive(Debug, Clone)]
pub struct IngressRequest {
    /// Path suffix after `/ingress/{channel_id}` ("", "/events", "/commands").
    pub path: String,
    /// Lower-cased header names.
    pub headers: HashMap<String, String>,
    pub body: Bytes,
}

/// What a channel plugin made of an ingress request.
#[derive(Debug, Clone)]
pub enum IngressOutcome {
    /// Normalized message events to run through the pipeline.
    Events(Vec<InboundEvent>),
    /// Platform handshake (Slack `url_verification`): echo this body back.
    Challenge(String),
    /// A `/async` slash-command invocation; reply text goes back to the user.
    Command(SlashCommand),
    /// Valid but irrelevant (bot echoes, unsupported subtypes).
    Ignored,
}

/// The outbound side: everything the pipeline can ask a channel to do.
#[async_trait]
pub trait ChannelPlugin: Send + Sync {
    fn info(&self) -> PluginInfo;

    /// Verify authenticity (signatures!) and normalize an ingress request.
    /// MUST return [`crate::error::AsyncError::Verification`] on bad signatures.
    async fn ingest(&self, req: IngressRequest) -> Result<IngressOutcome>;

    /// Execute one outbound action on the platform.
    async fn act(&self, action: &crate::action::ChannelAction) -> Result<()>;

    /// Liveness/auth check ("can I reach the platform with my token?").
    async fn health(&self) -> Result<()> {
        Ok(())
    }
}

/// Resolves message references into concrete context items.
#[async_trait]
pub trait ConnectorPlugin: Send + Sync {
    fn info(&self) -> PluginInfo;

    /// Return context items for the query, best-first. An empty vec is a
    /// normal answer ("nothing relevant"), errors are for real failures.
    async fn resolve(&self, query: &ResolveQuery) -> Result<Vec<ContextItem>>;

    async fn health(&self) -> Result<()> {
        Ok(())
    }
}

/// LLM capability used for the ambiguous-middle classification and for
/// suggesting message rewrites. Optional: the pipeline runs without one.
#[async_trait]
pub trait LlmProvider: Send + Sync {
    fn info(&self) -> PluginInfo;

    /// Classify a message against the team charter.
    async fn classify(&self, event: &InboundEvent, charter: &Charter) -> Result<Classification>;

    /// Suggest an improved version of the message that carries the missing
    /// context (used inside private nudges — the author decides).
    async fn suggest_rewrite(
        &self,
        event: &InboundEvent,
        context: &[ContextItem],
        charter: &Charter,
    ) -> Result<String>;
}

/// A notification to deliver outside the originating channel (digests, ...).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Notification {
    /// Logical event name ("weekly_digest", "nudge_fallback").
    pub topic: String,
    /// Recipient identifier meaningful to the provider.
    pub recipient: String,
    pub title: String,
    pub body: String,
}

/// Out-of-band delivery provider (Novu Connect, SMTP, ...). Optional.
#[async_trait]
pub trait NotifyProvider: Send + Sync {
    fn info(&self) -> PluginInfo;

    async fn deliver(&self, notification: &Notification) -> Result<()>;
}
