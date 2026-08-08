//! Metrics — a dependency-free counter registry rendered in the Prometheus
//! text exposition format at `GET /metrics`.
//!
//! Deliberately tiny: label sets are built by the caller into the series key,
//! so there is no metric-registry ceremony and no extra crate in the tree.

use dashmap::DashMap;
use std::sync::atomic::{AtomicU64, Ordering};

/// Counter names, kept in one place so the server and pipeline agree.
pub mod names {
    pub const EVENTS_TOTAL: &str = "ever_async_events_total";
    pub const EVENTS_DUPLICATE_TOTAL: &str = "ever_async_events_duplicate_total";
    pub const NUDGES_TOTAL: &str = "ever_async_nudges_total";
    pub const NUDGES_CANCELLED_TOTAL: &str = "ever_async_nudges_cancelled_total";
    /// Nudge timers that fired and found the nudge already claimed. Expected to
    /// grow with `replicas - 1` per nudge: it is the shape of the fan-out, not
    /// an error. Zero while `replicas = 1`.
    pub const NUDGES_CLAIM_LOST_TOTAL: &str = "ever_async_nudges_claim_lost_total";
    /// Pending nudges dropped at startup for being overdue by more than
    /// `[nudges] max_overdue_secs`. A restart inside the window moves this by
    /// zero; a long outage moves it once per nudge it swallowed, which is the
    /// only record that those messages were never answered.
    pub const NUDGES_STALE_DROPPED_TOTAL: &str = "ever_async_nudges_stale_dropped_total";
    pub const REWRITES_ACCEPTED_TOTAL: &str = "ever_async_rewrites_accepted_total";
    pub const CONTEXT_CARDS_TOTAL: &str = "ever_async_context_cards_total";
    pub const CONNECTOR_CALLS_TOTAL: &str = "ever_async_connector_calls_total";
    pub const LLM_CALLS_TOTAL: &str = "ever_async_llm_calls_total";
    pub const INGRESS_REJECTED_TOTAL: &str = "ever_async_ingress_rejected_total";
    pub const ACTIONS_TOTAL: &str = "ever_async_actions_total";
}

/// Human-readable HELP lines; anything without an entry is exported bare.
fn help_for(metric: &str) -> Option<&'static str> {
    match metric {
        names::EVENTS_TOTAL => Some("Messages observed, by channel."),
        names::EVENTS_DUPLICATE_TOTAL => Some("Webhook redeliveries suppressed by idempotency."),
        names::NUDGES_TOTAL => Some("Private nudges delivered."),
        names::NUDGES_CANCELLED_TOTAL => Some("Nudges dropped because the author self-corrected."),
        names::NUDGES_CLAIM_LOST_TOTAL => {
            Some("Nudge timers that fired after another replica had claimed the nudge.")
        }
        names::NUDGES_STALE_DROPPED_TOTAL => {
            Some("Pending nudges dropped at startup for being overdue beyond the cutoff.")
        }
        names::REWRITES_ACCEPTED_TOTAL => Some("Suggested rewrites the author chose to post."),
        names::CONTEXT_CARDS_TOTAL => Some("Context cards attached to threads."),
        names::CONNECTOR_CALLS_TOTAL => Some("Connector resolutions, by connector and outcome."),
        names::LLM_CALLS_TOTAL => Some("LLM calls, by provider, operation and outcome."),
        names::INGRESS_REJECTED_TOTAL => Some("Ingress requests rejected, by reason."),
        names::ACTIONS_TOTAL => Some("Outbound channel actions, by channel and kind."),
        _ => None,
    }
}

/// Process-wide counters. Cheap to clone via `Arc`, safe to share.
#[derive(Default)]
pub struct Metrics {
    /// Keyed by `metric_name` + rendered label set.
    series: DashMap<(String, String), AtomicU64>,
}

impl Metrics {
    pub fn new() -> Self {
        Self::default()
    }

    /// Increment `metric` with no labels.
    pub fn incr(&self, metric: &str) {
        self.incr_by(metric, &[], 1);
    }

    /// Increment `metric` with the given label pairs.
    pub fn incr_labeled(&self, metric: &str, labels: &[(&str, &str)]) {
        self.incr_by(metric, labels, 1);
    }

    pub fn incr_by(&self, metric: &str, labels: &[(&str, &str)], delta: u64) {
        let key = (metric.to_string(), render_labels(labels));
        self.series
            .entry(key)
            .or_default()
            .fetch_add(delta, Ordering::Relaxed);
    }

    /// Current value of a series — for tests and the status API.
    pub fn get(&self, metric: &str, labels: &[(&str, &str)]) -> u64 {
        self.series
            .get(&(metric.to_string(), render_labels(labels)))
            .map(|v| v.load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    /// Render every series in Prometheus text exposition format. Series are
    /// sorted so scrapes and diffs are stable.
    pub fn render_prometheus(&self) -> String {
        let mut rows: Vec<(String, String, u64)> = self
            .series
            .iter()
            .map(|e| {
                let ((metric, labels), value) =
                    (e.key().clone(), e.value().load(Ordering::Relaxed));
                (metric, labels, value)
            })
            .collect();
        rows.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));

        let mut out = String::new();
        let mut current = String::new();
        for (metric, labels, value) in rows {
            if metric != current {
                if let Some(help) = help_for(&metric) {
                    out.push_str(&format!("# HELP {metric} {help}\n"));
                }
                out.push_str(&format!("# TYPE {metric} counter\n"));
                current = metric.clone();
            }
            out.push_str(&format!("{metric}{labels} {value}\n"));
        }
        out
    }
}

fn render_labels(labels: &[(&str, &str)]) -> String {
    if labels.is_empty() {
        return String::new();
    }
    let inner: Vec<String> = labels
        .iter()
        .map(|(k, v)| format!("{k}=\"{}\"", escape(v)))
        .collect();
    format!("{{{}}}", inner.join(","))
}

fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_renders() {
        let m = Metrics::new();
        m.incr_labeled(names::EVENTS_TOTAL, &[("channel", "slack")]);
        m.incr_labeled(names::EVENTS_TOTAL, &[("channel", "slack")]);
        m.incr(names::NUDGES_TOTAL);
        assert_eq!(m.get(names::EVENTS_TOTAL, &[("channel", "slack")]), 2);

        let text = m.render_prometheus();
        assert!(text.contains("ever_async_events_total{channel=\"slack\"} 2"));
        assert!(text.contains("ever_async_nudges_total 1"));
        assert!(text.contains("# TYPE ever_async_events_total counter"));
    }

    #[test]
    fn label_values_are_escaped() {
        let m = Metrics::new();
        m.incr_labeled(names::LLM_CALLS_TOTAL, &[("error", "bad \"input\"")]);
        assert!(m.render_prometheus().contains("bad \\\"input\\\""));
    }
}
