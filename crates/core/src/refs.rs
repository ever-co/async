//! Reference extraction — finds the vague and concrete artifact references
//! inside a message ("the PR", "my last task", "ABC-123", "#482").

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

use crate::context::ArtifactKind;

/// A reference detected in message text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtractedRef {
    pub kind: ArtifactKind,
    /// The literal phrase that triggered extraction ("the PR", "ABC-123").
    pub phrase: String,
    /// A concrete key when one was present (issue key, PR number), else `None`
    /// — `None` means the connector must infer from author + recency.
    #[serde(default)]
    pub key: Option<String>,
}

fn issue_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b([A-Z][A-Z0-9]{1,9}-\d{1,6})\b").expect("static regex"))
}

fn pr_number_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:pr|pull request)\s*#?(\d{1,6})\b").expect("static regex")
    })
}

fn vague_pr_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:the|my|this|that)\s+(?:pr|pull request|mr|merge request)\b")
            .expect("static regex")
    })
}

fn vague_task_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:my|the|this|that)\s+(?:last\s+|latest\s+|current\s+)?(?:task|ticket|issue|story|card)\b")
            .expect("static regex")
    })
}

/// Extract structured references from message text.
///
/// Concrete keys (ABC-123, PR #42) yield refs with `key: Some(..)`;
/// vague phrases ("the PR", "my last task") yield `key: None` so
/// connectors fall back to author+recency inference.
pub fn extract_refs(text: &str) -> Vec<ExtractedRef> {
    let mut out = Vec::new();

    for cap in issue_key_re().captures_iter(text) {
        out.push(ExtractedRef {
            kind: ArtifactKind::Issue,
            phrase: cap[1].to_string(),
            key: Some(cap[1].to_string()),
        });
    }

    for cap in pr_number_re().captures_iter(text) {
        out.push(ExtractedRef {
            kind: ArtifactKind::PullRequest,
            phrase: cap[0].to_string(),
            key: Some(cap[1].to_string()),
        });
    }

    if out.iter().all(|r| r.kind != ArtifactKind::PullRequest) {
        if let Some(m) = vague_pr_re().find(text) {
            out.push(ExtractedRef {
                kind: ArtifactKind::PullRequest,
                phrase: m.as_str().to_string(),
                key: None,
            });
        }
    }

    if out
        .iter()
        .all(|r| r.kind != ArtifactKind::Issue && r.kind != ArtifactKind::Task)
    {
        if let Some(m) = vague_task_re().find(text) {
            out.push(ExtractedRef {
                kind: ArtifactKind::Task,
                phrase: m.as_str().to_string(),
                key: None,
            });
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_issue_keys() {
        let refs = extract_refs("please look at EVER-123 when you can");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].key.as_deref(), Some("EVER-123"));
    }

    #[test]
    fn extracts_vague_pr() {
        let refs = extract_refs("I finished the PR, can someone review?");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].kind, ArtifactKind::PullRequest);
        assert!(refs[0].key.is_none());
    }

    #[test]
    fn extracts_vague_task() {
        let refs = extract_refs("finished my last task, what's next?");
        assert!(refs
            .iter()
            .any(|r| r.kind == ArtifactKind::Task && r.key.is_none()));
    }

    #[test]
    fn clean_text_has_no_refs() {
        assert!(extract_refs("lunch at noon works for me").is_empty());
    }
}
