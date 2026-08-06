//! # ever-async-core
//!
//! The minimal kernel of [Ever Async](https://github.com/ever-co/ever-async):
//! domain types, plugin traits, the classification/enrichment pipeline,
//! policy, and storage. Everything platform-specific — Slack, GitHub, Jira,
//! Ever Gauzy, Anthropic, Novu — lives in plugins that depend on this crate
//! and nothing else.
//!
//! Design north star: **Source → Ever Async → Target.** Channels normalize
//! sources and execute targets; connectors turn vague references into
//! context; the pipeline decides; policy keeps it polite.

pub mod action;
pub mod charter;
pub mod classify;
pub mod config;
pub mod context;
pub mod digest;
pub mod error;
pub mod event;
pub mod pipeline;
pub mod plugin;
pub mod policy;
pub mod refs;
pub mod registry;
pub mod scheduler;
pub mod storage;

// Flat re-exports: plugins and binaries import from the crate root.
pub use action::{render_context_card, render_nudge, ActionEnvelope, ChannelAction};
pub use charter::Charter;
pub use classify::{heuristic_classify, Classification, HeuristicResult, Missing, Verdict};
pub use config::{
    section_bool, section_secret, section_str, AppConfig, PluginSection, ServerConfig,
    StorageConfig,
};
pub use context::{ArtifactKind, ContextItem, ResolveQuery};
pub use digest::{render_digest, DigestCounters};
pub use error::{AsyncError, Result};
pub use event::{InboundEvent, SlashCommand, UserRef};
pub use pipeline::{IngressReply, Pipeline};
pub use plugin::{
    ChannelPlugin, ConnectorPlugin, IngressOutcome, IngressRequest, LlmProvider, Notification,
    NotifyProvider, PluginInfo, PluginKind,
};
pub use policy::{ChannelPolicy, QuietHours, Sensitivity};
pub use refs::{extract_refs, ExtractedRef};
pub use registry::PluginRegistry;
pub use scheduler::NudgeScheduler;
pub use storage::{MemoryStorage, Storage};
#[cfg(feature = "sqlite")]
pub use storage::SqliteStorage;

// Re-export foundational deps so plugins need only `ever-async-core`.
pub use async_trait::async_trait;
pub use bytes;
pub use chrono;
pub use toml;
