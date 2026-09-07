//! Actions — the "Target" side of Source → Ever Async → Target.
//!
//! The pipeline emits [`ActionEnvelope`]s; the registry routes each to the
//! channel plugin named in `channel`, which translates it into platform API
//! calls. Design rule: nudges are ALWAYS private (ephemeral or DM) — the
//! bot never corrects anyone in public.

use serde::{Deserialize, Serialize};

use crate::charter::Charter;
use crate::context::ContextItem;

/// `action_id` of the "Post this" button on a nudge.
pub const ACTION_POST_REWRITE: &str = "post_rewrite";
/// `action_id` of the "Dismiss" button on a nudge.
pub const ACTION_DISMISS: &str = "dismiss";

/// Durable private nudge context. Discord buttons carry only the connection and
/// action IDs, so a DM click can recover its original guild after a restart.
#[derive(Clone, Serialize, Deserialize)]
pub struct StoredNudgeAction {
    pub id: String,
    pub tenant: String,
    pub connection_id: String,
    pub connection_revision: u64,
    pub application_id: String,
    pub workspace: String,
    pub conversation: String,
    pub message_id: String,
    pub author_id: String,
    pub rewrite: String,
    pub expires_at: i64,
}

impl std::fmt::Debug for StoredNudgeAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredNudgeAction")
            .field("id", &self.id)
            .field("tenant", &self.tenant)
            .field("connection_id", &self.connection_id)
            .field("content", &"[REDACTED]")
            .finish()
    }
}

/// Visual weight of an interactive button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ButtonStyle {
    Default,
    Primary,
    Danger,
}

/// One button on an interactive message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageButton {
    pub action_id: String,
    pub label: String,
    /// Opaque payload echoed back in [`crate::event::Interaction::value`].
    /// Platforms cap this (Slack: 2000 chars) — keep payloads small.
    pub value: String,
    pub style: ButtonStyle,
}

/// What a nudge's "Post this" button carries: enough to post the rewrite
/// into the right thread without any server-side session state, so a
/// restart never orphans a pending button.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewritePayload {
    /// Original message id, used as the thread root for the reply.
    #[serde(rename = "t")]
    pub thread_root: String,
    /// The suggested rewrite text.
    #[serde(rename = "r")]
    pub rewrite: String,
}

/// Largest button payload we will emit; Slack rejects values over 2000 chars.
const MAX_BUTTON_VALUE: usize = 1900;

impl RewritePayload {
    /// Encode for a button value, truncating the rewrite on a char boundary
    /// if the platform limit would be exceeded.
    pub fn encode(&self) -> String {
        let encoded = serde_json::to_string(self).unwrap_or_default();
        if encoded.len() <= MAX_BUTTON_VALUE {
            return encoded;
        }
        let overflow = encoded.len() - MAX_BUTTON_VALUE;
        let keep = self.rewrite.len().saturating_sub(overflow + 1);
        let mut cut = keep.min(self.rewrite.len());
        while cut > 0 && !self.rewrite.is_char_boundary(cut) {
            cut -= 1;
        }
        let trimmed = Self {
            thread_root: self.thread_root.clone(),
            rewrite: self.rewrite[..cut].to_string(),
        };
        serde_json::to_string(&trimmed).unwrap_or_default()
    }

    pub fn decode(value: &str) -> Option<Self> {
        serde_json::from_str(value).ok()
    }
}

/// A channel-agnostic outbound action.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChannelAction {
    /// Private, only-the-author-sees-it nudge (Slack ephemeral).
    Ephemeral {
        conversation: String,
        user: String,
        text: String,
    },
    /// Private nudge carrying buttons ("Post this" / "Dismiss").
    EphemeralWithButtons {
        conversation: String,
        user: String,
        text: String,
        buttons: Vec<MessageButton>,
    },
    /// Public reply inside the message's thread (context cards, accepted
    /// rewrites).
    ThreadReply {
        conversation: String,
        thread_root: String,
        text: String,
    },
    /// Public message in a conversation with no thread (charter on join).
    Post { conversation: String, text: String },
    /// Direct message to a user (fallback when ephemeral is unsupported).
    DirectMessage { user: String, text: String },
    /// Replace an interactive message in place via its callback URL —
    /// how a clicked nudge stops being a nudge.
    Replace { response_url: String, text: String },
}

/// An action addressed to a specific channel plugin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionEnvelope {
    /// Registry id of the channel plugin that must perform this.
    pub channel: String,
    pub action: ChannelAction,
}

/// Render resolved context items as a compact thread-reply card.
pub fn render_context_card(items: &[ContextItem]) -> String {
    let mut out = String::from("🔎 Context:\n");
    for item in items {
        let status = if item.status.is_empty() {
            String::new()
        } else {
            format!(" — {}", item.status)
        };
        out.push_str(&format!(
            "• <{}|{}>{} _(via {})_\n",
            item.url, item.title, status, item.source
        ));
    }
    out
}

/// Render the private nudge text shown to a message author.
pub fn render_nudge(reasons: &[String], rewrite: Option<&str>) -> String {
    let mut out =
        String::from("👋 Your message may be missing context for others to act on it async.\n");
    for r in reasons {
        out.push_str(&format!("• {r}\n"));
    }
    if let Some(rw) = rewrite {
        out.push_str("\nSuggested version you could post:\n> ");
        out.push_str(&rw.replace('\n', "\n> "));
        out.push('\n');
    }
    out.push_str("\n_Only you can see this. `/async help` for options._");
    out
}

/// Buttons for a nudge that carries a suggested rewrite.
pub fn nudge_buttons(thread_root: &str, rewrite: &str) -> Vec<MessageButton> {
    let payload = RewritePayload {
        thread_root: thread_root.to_string(),
        rewrite: rewrite.to_string(),
    };
    vec![
        MessageButton {
            action_id: ACTION_POST_REWRITE.to_string(),
            label: "Post this".to_string(),
            value: payload.encode(),
            style: ButtonStyle::Primary,
        },
        MessageButton {
            action_id: ACTION_DISMISS.to_string(),
            label: "Dismiss".to_string(),
            value: String::new(),
            style: ButtonStyle::Default,
        },
    ]
}

/// How an accepted rewrite appears in the thread. Attribution is explicit:
/// the bot never impersonates a person.
pub fn render_accepted_rewrite(user_id: &str, rewrite: &str) -> String {
    format!("<@{user_id}> adds context:\n{rewrite}")
}

/// The message posted when Ever Async is invited to a conversation.
pub fn render_charter_intro(charter: &Charter) -> String {
    format!(
        "👋 *Ever Async* is now watching this channel.\n\n\
         I quietly help messages carry enough context to be answered async — \
         I attach links your tools already know about, and if something looks \
         unclear I nudge the author *privately* (nobody else sees it).\n\n\
         Our communication charter:\n{}\n\
         `/async status` to see settings · `/async off` to switch me off here.",
        charter.render()
    )
}
