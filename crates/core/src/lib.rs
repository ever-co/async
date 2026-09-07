//! # ever-async-core
//!
//! The minimal kernel of [Ever Async](https://github.com/ever-co/ever-async):
//! domain types, plugin traits, the classification/enrichment pipeline,
//! policy, metrics, and storage. Everything platform-specific — Slack, GitHub,
//! Jira, Ever Gauzy, OpenAI, OpenRouter, Anthropic, Gemini, Grok, Ollama,
//! Novu — lives in plugins that depend on this crate and nothing else.
//!
//! Design north star: **Source → Ever Async → Target.** Channels normalize
//! sources and execute targets; connectors turn vague references into
//! context; the pipeline decides; policy keeps it polite.

pub mod action;
pub mod auth;
pub mod charter;
pub mod classify;
pub mod config;
pub mod connections;
pub mod context;
pub mod digest;
pub mod error;
pub mod event;
pub mod llm_router;
pub mod metrics;
pub mod pipeline;
pub mod plugin;
pub mod policy;
pub mod refs;
pub mod registry;
pub mod runtime;
pub mod scheduler;
pub mod storage;
pub mod tenant;

// Flat re-exports: plugins and binaries import from the crate root.
pub use action::{
    nudge_buttons, render_accepted_rewrite, render_charter_intro, render_context_card,
    render_nudge, ActionEnvelope, ButtonStyle, ChannelAction, MessageButton, RewritePayload,
    StoredNudgeAction, ACTION_DISMISS, ACTION_POST_REWRITE,
};
pub use auth::{AuthMode, Credential, IssuedSession, Principal, Role};
pub use charter::Charter;
pub use classify::{heuristic_classify, Classification, HeuristicResult, Missing, Verdict};
pub use config::{
    section_bool, section_int, section_map, section_secret, section_secret_opt, section_str,
    AppConfig, AuthConfig, DigestConfig, LlmConfig, NudgeConfig, PluginSection, ServerConfig,
    StorageConfig,
};
pub use connections::{
    ConnectionCipher, ConnectionSecrets, ConnectionVerifier, EncryptedConnectionSecrets,
    ResolvedConnection, TenantConnection, VerifiedConnection,
};
pub use context::{ArtifactKind, ContextItem, ResolveQuery};
pub use digest::{render_digest, DigestCounters};
pub use error::{AsyncError, Result};
pub use event::{ChannelJoin, InboundEvent, Interaction, SlashCommand, UserRef};
pub use llm_router::LlmRouter;
pub use metrics::Metrics;
pub use pipeline::{Background, IngressReply, Pipeline};
pub use plugin::{
    AuthProvider, ChannelPlugin, ConnectorPlugin, IngressOutcome, IngressRequest, LlmProvider,
    ModelInfo, Notification, NotifyProvider, PluginInfo, PluginKind,
};
pub use policy::{ChannelPolicy, QuietHours, Sensitivity};
pub use refs::{extract_refs, refs_from_links, ExtractedRef};
pub use registry::PluginRegistry;
pub use runtime::{ChannelInstance, ConnectionFactory, ConnectionRuntime};
pub use scheduler::NudgeScheduler;
#[cfg(feature = "sqlite")]
pub use storage::SqliteStorage;
pub use storage::{MemoryStorage, PendingNudge, Storage};
pub use tenant::{validate_slug, Membership, Tenant, WorkspaceBinding, DEFAULT_TENANT};

// Re-export foundational deps so plugins need only `ever-async-core`.
pub use async_trait::async_trait;
pub use bytes;
pub use chrono;
pub use serde_json;
pub use toml;
