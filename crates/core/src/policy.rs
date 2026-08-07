//! Per-conversation behavior policy: on/off, sensitivity, nudge delay,
//! quiet hours, confidence threshold, link enrichment.

use chrono::{NaiveTime, Timelike, Utc};
use serde::{Deserialize, Serialize};

/// How aggressively the classifier flags low-context messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Sensitivity {
    /// Flag anything plausibly low-context.
    High,
    /// Flag clear cases.
    Balanced,
    /// Only flag textbook cases (naked greeting, artifact with no link).
    /// Default: false positives are the product's #1 kill risk.
    #[default]
    Conservative,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuietHours {
    /// Inclusive start, UTC ("22:00").
    pub start: NaiveTime,
    /// Exclusive end, UTC ("07:00"). `start > end` wraps midnight.
    pub end: NaiveTime,
}

impl QuietHours {
    pub fn is_quiet_now(&self) -> bool {
        let now = Utc::now().time();
        let now = NaiveTime::from_hms_opt(now.hour(), now.minute(), 0).unwrap_or(now);
        if self.start <= self.end {
            now >= self.start && now < self.end
        } else {
            now >= self.start || now < self.end
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelPolicy {
    pub enabled: bool,
    pub sensitivity: Sensitivity,
    /// Wait this long for the author to add context on their own before
    /// nudging (the "couple of minutes" window).
    pub nudge_delay_secs: u64,
    /// Minimum connector confidence before context is posted publicly.
    pub min_confidence: f32,
    #[serde(default)]
    pub quiet_hours: Option<QuietHours>,
    /// Enrich links the author already posted with live status from the
    /// connectors. Platform previews show a title; this shows whether the
    /// PR is approved or the ticket is blocked.
    #[serde(default = "default_true")]
    pub unfurl_links: bool,
}

impl Default for ChannelPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            sensitivity: Sensitivity::Conservative,
            nudge_delay_secs: 150,
            min_confidence: 0.7,
            quiet_hours: None,
            unfurl_links: true,
        }
    }
}
