//! Context items — what connectors return when they resolve a vague
//! reference ("the PR", "my last task") into a concrete artifact.

use serde::{Deserialize, Serialize};

use crate::event::UserRef;
use crate::refs::ExtractedRef;

/// The kind of artifact a context item points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    PullRequest,
    Issue,
    Task,
    Document,
    Conversation,
    Other,
}

/// A concrete piece of context resolved by a connector.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextItem {
    /// Registry id of the connector that produced this ("github", "jira", "gauzy").
    pub source: String,
    pub kind: ArtifactKind,
    pub title: String,
    pub url: String,
    /// Short human status line ("open, review requested", "In Progress").
    #[serde(default)]
    pub status: String,
    /// Optional one-line snippet/description.
    #[serde(default)]
    pub snippet: String,
    /// Connector's confidence that this is what the author meant, 0.0–1.0.
    pub confidence: f32,
}

/// What the pipeline hands a connector when asking it to resolve references.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolveQuery {
    /// Verified source installation; never a provider-global registry key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    /// Async tenant resolved by the pipeline from the trusted workspace
    /// binding, never from the webhook's tenant field. An absent scope stays
    /// empty so older serialized queries cannot authorize a scoped connector.
    #[serde(default)]
    pub tenant: String,
    /// Registry id of the verified channel plugin (for example `slack`).
    #[serde(default)]
    pub channel: String,
    /// Platform workspace id from the verified inbound event. A default
    /// tenant alone does not distinguish unbound self-hosted workspaces.
    #[serde(default)]
    pub workspace: String,
    /// The message author — connectors bias toward artifacts the author
    /// touched recently (their open PRs, their assigned tasks).
    pub author: UserRef,
    /// Full message text for keyword matching.
    pub text: String,
    /// Structured references extracted from the message.
    pub refs: Vec<ExtractedRef>,
    /// Channel conversation, usable as a topic hint.
    pub conversation: String,
}
