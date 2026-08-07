//! Reference extraction — finds the vague and concrete artifact references
//! inside a message ("the PR", "my last task", "ABC-123", "#482"), plus the
//! links it already carries so connectors can enrich them with live status.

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
    /// Set when this reference came from a URL the author already posted.
    /// Connectors match their own host and enrich it (status, assignee)
    /// beyond what the platform's own link preview shows.
    #[serde(default)]
    pub url: Option<String>,
}

impl ExtractedRef {
    /// A reference parsed out of message prose.
    pub fn phrase(kind: ArtifactKind, phrase: impl Into<String>, key: Option<String>) -> Self {
        Self {
            kind,
            phrase: phrase.into(),
            key,
            url: None,
        }
    }

    /// A reference to a link the author already included.
    pub fn link(url: impl Into<String>) -> Self {
        let url = url.into();
        Self {
            kind: ArtifactKind::Other,
            phrase: url.clone(),
            key: None,
            url: Some(url),
        }
    }

    /// True when this reference is a bare link (no prose key to match on).
    pub fn is_link(&self) -> bool {
        self.url.is_some()
    }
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
        out.push(ExtractedRef::phrase(
            ArtifactKind::Issue,
            &cap[1],
            Some(cap[1].to_string()),
        ));
    }

    for cap in pr_number_re().captures_iter(text) {
        out.push(ExtractedRef::phrase(
            ArtifactKind::PullRequest,
            &cap[0],
            Some(cap[1].to_string()),
        ));
    }

    if out.iter().all(|r| r.kind != ArtifactKind::PullRequest) {
        if let Some(m) = vague_pr_re().find(text) {
            out.push(ExtractedRef::phrase(
                ArtifactKind::PullRequest,
                m.as_str(),
                None,
            ));
        }
    }

    if out
        .iter()
        .all(|r| r.kind != ArtifactKind::Issue && r.kind != ArtifactKind::Task)
    {
        if let Some(m) = vague_task_re().find(text) {
            out.push(ExtractedRef::phrase(ArtifactKind::Task, m.as_str(), None));
        }
    }

    out
}

/// Turn the links a message already carries into references, so connectors
/// can attach live status to them (feature: enriched unfurls).
///
/// The core deliberately does not know which host belongs to which tool —
/// every connector inspects [`ExtractedRef::url`] and claims its own.
pub fn refs_from_links(links: &[String]) -> Vec<ExtractedRef> {
    links
        .iter()
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
        .map(ExtractedRef::link)
        .collect()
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

    #[test]
    fn links_become_link_refs() {
        let refs = refs_from_links(&[
            "https://github.com/ever-co/ever-async/pull/7".to_string(),
            "not-a-url".to_string(),
        ]);
        assert_eq!(refs.len(), 1);
        assert!(refs[0].is_link());
        assert_eq!(
            refs[0].url.as_deref(),
            Some("https://github.com/ever-co/ever-async/pull/7")
        );
    }
}
