//! Message classification — is this message actionable async, or is it
//! missing the context someone would need to respond?
//!
//! Two layers: fast deterministic heuristics here (no tokens, microseconds),
//! and an optional [`crate::plugin::LlmProvider`] for the ambiguous middle.
//! Policy sensitivity decides how much of the middle gets flagged.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

use crate::context::ArtifactKind;
use crate::event::InboundEvent;
use crate::refs::{extract_refs, ExtractedRef};

/// What a message is missing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Missing {
    /// No actionable detail at all ("Hi, can I get some help?").
    Details,
    /// References an artifact but includes no link to it.
    Link { artifact: ArtifactKind },
    /// Asks for action but tags nobody.
    Recipients,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Clear,
    LowContext,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Classification {
    pub verdict: Verdict,
    pub missing: Vec<Missing>,
    /// Human-readable reasons, phrased for the private nudge.
    pub reasons: Vec<String>,
    /// 0.0–1.0 confidence in the verdict.
    pub confidence: f32,
}

impl Classification {
    pub fn clear(confidence: f32) -> Self {
        Self {
            verdict: Verdict::Clear,
            missing: vec![],
            reasons: vec![],
            confidence,
        }
    }
}

/// Heuristic outcome: the classification plus whether the rules consider it
/// certain enough to act on without LLM confirmation.
#[derive(Debug, Clone)]
pub struct HeuristicResult {
    pub classification: Classification,
    /// True when a textbook rule matched (or clearly did not) — the
    /// conservative sensitivity only acts on `certain` results.
    pub certain: bool,
    /// References extracted while classifying, reusable for enrichment.
    pub refs: Vec<ExtractedRef>,
}

fn naked_greeting_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^\s*(hi|hii+|hello|hey|yo|good\s+(morning|afternoon|evening))\s*[!,.\s]*(team|all|everyone|guys|folks)?\s*[!,.?\s]*$")
            .expect("static regex")
    })
}

fn help_plea_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(can\s+(i|we)\s+get\s+(some\s+)?help|i\s+need\s+(some\s+)?help|can\s+(someone|somebody|anyone)\s+help|need\s+a\s+hand|quick\s+question)\b")
            .expect("static regex")
    })
}

fn action_request_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(review|look\s+at|check|approve|merge|deploy|what('| i)?s\s+next|give\s+me\s+direction)\b")
            .expect("static regex")
    })
}

/// Classify a message with deterministic rules only.
pub fn heuristic_classify(event: &InboundEvent) -> HeuristicResult {
    let text = event.text.trim();
    let refs = extract_refs(text);
    let has_links = !event.links.is_empty();
    let word_count = text.split_whitespace().count();

    // Rule 1 — naked greeting / contentless help plea: textbook low-context.
    let greeting = naked_greeting_re().is_match(text);
    let plea = help_plea_re().is_match(text) && word_count <= 12 && !has_links;
    if greeting || plea {
        return HeuristicResult {
            classification: Classification {
                verdict: Verdict::LowContext,
                missing: vec![Missing::Details],
                reasons: vec![
                    "It doesn't say what you need yet — others can't act on it asynchronously."
                        .to_string(),
                ],
                confidence: 0.95,
            },
            certain: true,
            refs,
        };
    }

    // Rule 2 — mentions an artifact ("the PR", "my last task", ABC-123)
    // with no link, while asking for action: missing the damn link.
    let vague_refs: Vec<&ExtractedRef> = refs.iter().filter(|r| r.key.is_none()).collect();
    if !vague_refs.is_empty() && !has_links && action_request_re().is_match(text) {
        let artifact = vague_refs[0].kind;
        let phrase = vague_refs[0].phrase.clone();
        return HeuristicResult {
            classification: Classification {
                verdict: Verdict::LowContext,
                missing: vec![Missing::Link { artifact }],
                reasons: vec![format!(
                    "\"{phrase}\" has no link — readers would have to search for it."
                )],
                confidence: 0.9,
            },
            certain: true,
            refs,
        };
    }

    // Rule 3 — clearly fine: has links, or is substantial.
    if has_links || word_count >= 30 {
        return HeuristicResult {
            classification: Classification::clear(0.9),
            certain: true,
            refs,
        };
    }

    // The ambiguous middle: short-ish, no links, no strong pattern.
    HeuristicResult {
        classification: Classification::clear(0.55),
        certain: false,
        refs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::UserRef;
    use chrono::Utc;

    fn event(text: &str, links: Vec<String>) -> InboundEvent {
        InboundEvent {
            connection_id: None,
            tenant: crate::tenant::DEFAULT_TENANT.into(),
            channel: "test".into(),
            workspace: "w".into(),
            conversation: "c".into(),
            message_id: "1".into(),
            thread_root: None,
            author: UserRef {
                id: "u1".into(),
                display_name: "U".into(),
                is_bot: false,
            },
            text: text.into(),
            links,
            mentions: vec![],
            is_edit: false,
            received_at: Utc::now(),
        }
    }

    #[test]
    fn naked_greeting_is_low_context() {
        let r = heuristic_classify(&event("Hi team!", vec![]));
        assert_eq!(r.classification.verdict, Verdict::LowContext);
        assert!(r.certain);
    }

    #[test]
    fn help_plea_is_low_context() {
        let r = heuristic_classify(&event("Hi, can I get some help please?", vec![]));
        assert_eq!(r.classification.verdict, Verdict::LowContext);
        assert!(r.certain);
    }

    #[test]
    fn pr_without_link_is_low_context() {
        let r = heuristic_classify(&event("I finished the PR, can someone review it?", vec![]));
        assert_eq!(r.classification.verdict, Verdict::LowContext);
        assert!(matches!(r.classification.missing[0], Missing::Link { .. }));
    }

    #[test]
    fn message_with_link_is_clear() {
        let r = heuristic_classify(&event(
            "PR ready: please review",
            vec!["https://github.com/ever-co/x/pull/1".into()],
        ));
        assert_eq!(r.classification.verdict, Verdict::Clear);
        assert!(r.certain);
    }
}
