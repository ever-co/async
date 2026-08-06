//! Digest — the value-proof loop: what did Ever Async actually do this week?

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigestCounters {
    pub events_seen: u64,
    pub nudges_sent: u64,
    pub context_items_attached: u64,
}

pub fn render_digest(period: &str, c: &DigestCounters) -> String {
    format!(
        "📊 Ever Async — {period}\n\
         • Messages observed: {}\n\
         • Private nudges sent: {}\n\
         • Context links attached: {}\n",
        c.events_seen, c.nudges_sent, c.context_items_attached
    )
}
