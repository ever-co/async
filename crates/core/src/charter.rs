//! The communication charter — the team's own async-communication rules.
//!
//! Nudges always cite the charter, so the bot enforces the team's norms
//! rather than its own opinions. Workspaces can replace the default text.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Charter {
    pub rules: Vec<String>,
}

impl Default for Charter {
    fn default() -> Self {
        Self {
            rules: vec![
                "Give context immediately — explain what you need in the first message; \
                 link a document for anything complex."
                    .to_string(),
                "Tag the relevant people — untagged messages get missed in busy channels."
                    .to_string(),
                "If it has a link, include the link — the ticket, the PR, the doc, the \
                 conversation you are referring to."
                    .to_string(),
            ],
        }
    }
}

impl Charter {
    /// Render the charter as a bullet list for channel posts and prompts.
    pub fn render(&self) -> String {
        self.rules.iter().map(|r| format!("• {r}\n")).collect()
    }
}
