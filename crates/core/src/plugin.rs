//! Plugin traits — the entire extension surface of Ever Async.
//!
//! Five kinds of plugin, all object-safe, all swappable:
//! - [`ChannelPlugin`]  — moves messages in/out of a platform (Slack, Discord, ...)
//! - [`ConnectorPlugin`] — resolves references into context (GitHub, Jira, Gauzy, ...)
//! - [`LlmProvider`]     — classification + rewrite suggestions (OpenAI, OpenRouter,
//!   Anthropic, Gemini, Grok, Ollama, ...)
//! - [`NotifyProvider`]  — out-of-band delivery (Novu, email, ...)
//! - [`AuthProvider`]    — turns a credential into a [`Principal`] (static tokens,
//!   local Argon2id users, browser SSO). Optional: with none configured the server
//!   runs in [`crate::auth::AuthMode::LocalTrusted`].
//!
//! Storage is deliberately NOT in that list: [`crate::storage::Storage`] is a trait
//! with several implementations, but it is infrastructure the core owns rather than
//! an extension point a third party plugs into.
//!
//! Plugins depend ONLY on `ever-async-core`. The core never depends on a plugin.
//! (LLM plugins may additionally share `ever-async-llm-shared`, which is itself
//! a core-only crate holding the prompts every provider sends.)

use async_trait::async_trait;
use bytes::Bytes;
use std::collections::HashMap;

use crate::auth::{Credential, IssuedSession, Principal};
use crate::charter::Charter;
use crate::classify::Classification;
use crate::context::{ContextItem, ResolveQuery};
use crate::error::Result;
use crate::event::{ChannelJoin, InboundEvent, Interaction, SlashCommand};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    Channel,
    Connector,
    Llm,
    Notify,
    Auth,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PluginInfo {
    /// Registry id, stable and lowercase ("slack", "github", "openrouter").
    pub id: String,
    pub name: String,
    pub version: String,
    pub kind: PluginKind,
    /// For LLM providers: the model currently selected. Surfaced by
    /// `GET /api/v1/status` so operators can see what is actually running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl PluginInfo {
    /// Convenience constructor for the common (non-LLM) case.
    pub fn new(id: &str, name: &str, version: &str, kind: PluginKind) -> Self {
        Self {
            id: id.to_string(),
            name: name.to_string(),
            version: version.to_string(),
            kind,
            model: None,
        }
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }
}

/// A raw inbound HTTP request handed to a channel plugin for verification
/// and parsing (`POST /ingress/{channel_id}`).
#[derive(Debug, Clone)]
pub struct IngressRequest {
    /// Path suffix after `/ingress/{channel_id}` ("", "/events", "/commands",
    /// "/interactions").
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
    /// A button press on a nudge ("Post this" / "Dismiss").
    Interaction(Interaction),
    /// Ever Async was added to a conversation — answer with the charter.
    Joined(ChannelJoin),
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
    ///
    /// Queries may contain link references ([`crate::refs::ExtractedRef::url`]);
    /// a connector claims the URLs on hosts it owns and ignores the rest.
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

    /// Models this provider can be pointed at, for the dashboard's model
    /// picker. Providers with a catalog API (OpenRouter) return it live;
    /// others return their statically known list or an empty vec.
    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        Ok(Vec::new())
    }
}

/// One selectable model, as shown in the dashboard's provider view.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ModelInfo {
    /// Provider-native model id, e.g. "anthropic/claude-sonnet-5".
    pub id: String,
    /// Human label; falls back to `id` when the provider gives no name.
    #[serde(default)]
    pub name: String,
    /// Context window in tokens, when the provider publishes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u64>,
    /// Free-form pricing note ("$3/M in · $15/M out"), when published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<String>,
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

/// Authenticates callers of the dashboard and REST API. **Optional** — with
/// no provider configured the server runs in `local_trusted` mode, which is
/// the right default for a self-hosted deployment on a private network.
///
/// This is the `AuthProvider` trait `ever-co/ever-os` specifies in
/// `docs/spec/15-auth-and-deployment.md` but never implemented; keeping the
/// shape identical means an ever-os provider can be lifted across unchanged.
#[async_trait]
pub trait AuthProvider: Send + Sync {
    fn info(&self) -> PluginInfo;

    /// Turn a presented credential into a verified [`Principal`].
    ///
    /// MUST return [`crate::error::AsyncError::Unauthorized`] for **every**
    /// failure — unknown subject, bad secret, expired session — so callers
    /// cannot distinguish them and enumerate users.
    async fn authenticate(&self, credential: &Credential) -> Result<Principal>;

    /// Exchange a username and password for a session token. Providers that
    /// only verify externally-issued credentials leave this unimplemented,
    /// and the server then serves no login endpoint.
    async fn login(&self, _user: &str, _password: &str) -> Result<IssuedSession> {
        Err(crate::error::AsyncError::Unauthorized(
            "this auth provider does not issue sessions".into(),
        ))
    }

    /// Whether [`AuthProvider::login`] is real, so the dashboard knows to
    /// render a login form instead of asking for a token.
    fn supports_login(&self) -> bool {
        false
    }

    async fn health(&self) -> Result<()> {
        Ok(())
    }
}
