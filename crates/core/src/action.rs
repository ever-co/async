//! Actions — the "Target" side of Source → Ever Async → Target.
//!
//! The pipeline emits [`ActionEnvelope`]s; the registry routes each to the
//! channel plugin named in `channel`, which translates it into platform API
//! calls. Design rule: nudges are ALWAYS private (ephemeral or DM) — the
//! bot never corrects anyone in public.

use serde::{Deserialize, Serialize};

use crate::context::ContextItem;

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
    /// Public reply inside the message's thread (context cards).
    ThreadReply {
        conversation: String,
        thread_root: String,
        text: String,
    },
    /// Direct message to a user (fallback when ephemeral is unsupported).
    DirectMessage { user: String, text: String },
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
