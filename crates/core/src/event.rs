//! Inbound events — the normalized "Source" side of Source → Ever Async → Target.
//!
//! Every channel plugin translates its platform's webhook payloads into
//! [`InboundEvent`]s; nothing downstream ever sees a platform-specific shape.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Serde default for a payload written before events carried a tenant.
fn default_tenant() -> String {
    crate::tenant::DEFAULT_TENANT.to_string()
}

/// Identifies a user on a specific channel platform.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserRef {
    /// Platform-native user id (e.g. Slack `U12345`).
    pub id: String,
    /// Best-effort display name; may be empty when the platform omits it.
    #[serde(default)]
    pub display_name: String,
    /// True when the author is a bot/app (including ourselves) — the
    /// pipeline never classifies or nudges bot traffic.
    #[serde(default)]
    pub is_bot: bool,
}

/// A normalized message event produced by a channel plugin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboundEvent {
    /// Opaque installation id, stamped by verified managed ingress only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    /// The tenant this message belongs to.
    ///
    /// A channel plugin cannot know it — a webhook carries a workspace id, not
    /// a customer — so the pipeline resolves it once per event from the
    /// [`crate::tenant::WorkspaceBinding`] and writes it here before any
    /// storage call. It defaults to [`crate::tenant::DEFAULT_TENANT`] so a
    /// payload that omits it (every self-hosted one, and every plugin written
    /// before tenancy) lands in the implicit single tenant.
    #[serde(default = "default_tenant")]
    pub tenant: String,
    /// Registry id of the channel plugin that produced this ("slack", ...).
    pub channel: String,
    /// Platform workspace/tenant (Slack team id, Discord guild id, ...).
    pub workspace: String,
    /// Conversation the message was posted in (Slack channel id, ...).
    pub conversation: String,
    /// Platform-native message id/timestamp (Slack `ts`).
    pub message_id: String,
    /// Root message id when this is a thread reply; `None` for top-level.
    #[serde(default)]
    pub thread_root: Option<String>,
    pub author: UserRef,
    /// Plain-text body (mentions resolved to `@name` where possible).
    pub text: String,
    /// URLs the author included, extracted by the channel plugin.
    #[serde(default)]
    pub links: Vec<String>,
    /// Users explicitly mentioned in the message.
    #[serde(default)]
    pub mentions: Vec<UserRef>,
    /// True when this event is an edit of an earlier message.
    #[serde(default)]
    pub is_edit: bool,
    pub received_at: DateTime<Utc>,
}

impl InboundEvent {
    /// Stable key identifying the message across the pipeline
    /// (dedupe, nudge scheduling, follow-up detection).
    pub fn message_key(&self) -> String {
        format!(
            "{}:{}:{}",
            self.scope_channel(),
            self.conversation,
            self.message_id
        )
    }

    /// Storage and policy namespace. Provider ids remain available for metrics.
    pub fn scope_channel(&self) -> &str {
        self.connection_id.as_deref().unwrap_or(&self.channel)
    }

    pub fn is_thread_reply(&self) -> bool {
        self.thread_root.is_some()
    }
}

/// A slash-command invocation (`/async ...`) forwarded by a channel plugin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlashCommand {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    pub channel: String,
    pub workspace: String,
    pub conversation: String,
    pub user: UserRef,
    /// Raw argument text after the command name (e.g. "sensitivity high").
    pub text: String,
    /// Platform callback URL for delayed responses, when provided.
    #[serde(default)]
    pub response_url: Option<String>,
}

/// A button press on an interactive message (the "Post this" flow).
///
/// Nudges carry buttons so accepting a suggestion is one click instead of
/// homework — the product only works if the nudge *saves* the author time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Interaction {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    pub channel: String,
    pub workspace: String,
    pub conversation: String,
    pub user: UserRef,
    /// Which button: [`crate::action::ACTION_POST_REWRITE`] / [`crate::action::ACTION_DISMISS`].
    pub action_id: String,
    /// Opaque payload the button carried (see [`crate::action::RewritePayload`]).
    pub value: String,
    /// Platform callback URL used to replace the interactive message in place.
    #[serde(default)]
    pub response_url: Option<String>,
}

/// A lifecycle event on a conversation — the bot was invited to a channel.
///
/// Ever Async answers this by posting the team charter, so members learn the
/// rules the bot will cite before it ever nudges anyone.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelJoin {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    pub channel: String,
    pub workspace: String,
    pub conversation: String,
}
