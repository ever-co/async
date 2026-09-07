//! Jira connector — resolves concrete issue keys (`EVER-123`), vague
//! "my last task" references, and the Jira links a message already carries
//! into [`ContextItem`]s via the Jira Cloud REST API v3.
//!
//! A link the author pasted is the unambiguous case: it names one issue, so
//! it is fetched directly at [`LINK_CONFIDENCE`] and answered with what the
//! platform preview leaves out — the status and who it sits with.
//!
//! Config (`[connectors.jira]`):
//!
//! ```toml
//! [connectors.jira]
//! base_url = "https://yourorg.atlassian.net"
//! email = "bot@yourorg.com"
//! api_token_env = "JIRA_API_TOKEN"   # the token lives ONLY in the env var
//!
//! [connectors.jira.user_map]
//! # chat user id -> Jira accountId (assignee searches need the accountId)
//! U0123ABC = "5b10ac8d82e05b22cc7d4ef5"
//! ```
//!
//! `base_url` doubles as the link matcher's authority: only URLs on that host
//! (and under its path prefix, for Jira Server installs mounted at `/jira`)
//! are claimed. Everything else is silently left to the other connectors.

use std::collections::{HashMap, HashSet};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde::Deserialize;
use url::Url;

use ever_async_core::async_trait;
use ever_async_core::{
    section_secret, section_str, ArtifactKind, AsyncError, ConnectorPlugin, ContextItem,
    PluginInfo, PluginKind, PluginSection, ResolveQuery, Result,
};

/// Confidence for an issue fetched by its exact key.
const KEY_CONFIDENCE: f32 = 0.95;
/// Confidence for an issue named by a URL in the message — an exact link is
/// not a guess, so it outranks every inferred match.
const LINK_CONFIDENCE: f32 = 0.99;
/// Confidence for the author's sole in-progress issue on a vague reference.
const SOLE_IN_PROGRESS_CONFIDENCE: f32 = 0.8;
/// Ceiling for every other inferred (assignee-search) match.
const INFERRED_CONFIDENCE_CAP: f32 = 0.7;

/// Jira Cloud connector: exact-key lookups, link enrichment, and
/// author/recency inference.
pub struct JiraConnector {
    /// Site base URL without a trailing slash ("https://yourorg.atlassian.net").
    base_url: String,
    /// `host[:port]` of `base_url`, used to claim links.
    link_host: String,
    /// Path prefix of `base_url` ("" for Jira Cloud, "/jira" for a Server
    /// install mounted under a path). Never has a trailing slash.
    link_path: String,
    /// Precomputed `Basic <base64(email:token)>` header value. Never logged.
    auth_header: String,
    /// Chat user id → Jira accountId, from `[connectors.jira.user_map]`.
    user_map: HashMap<String, String>,
    client: reqwest::Client,
}

impl JiraConnector {
    /// Build the connector from its `[connectors.jira]` section.
    pub fn from_config(section: &PluginSection) -> Result<Self> {
        let base_url = section_str(section, "base_url")
            .ok_or_else(|| AsyncError::Config("missing `base_url` in [connectors.jira]".into()))?
            .trim_end_matches('/')
            .to_string();
        // An unparseable base_url breaks every REST call, not just links.
        let parsed = Url::parse(&base_url).map_err(|e| {
            AsyncError::Config(format!("invalid `base_url` in [connectors.jira]: {e}"))
        })?;
        let link_host = url_authority(&parsed).ok_or_else(|| {
            AsyncError::Config("`base_url` in [connectors.jira] has no host".into())
        })?;
        let link_path = parsed.path().trim_end_matches('/').to_string();
        let email = section_str(section, "email")
            .ok_or_else(|| AsyncError::Config("missing `email` in [connectors.jira]".into()))?;
        let token = section_secret(section, "api_token")?;
        let auth_header = format!("Basic {}", BASE64.encode(format!("{email}:{token}")));

        let user_map = section
            .get("user_map")
            .and_then(|v| v.as_table())
            .map(|table| {
                table
                    .iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();

        let client = reqwest::Client::builder()
            .build()
            .map_err(|e| AsyncError::Config(format!("jira http client: {e}")))?;

        Ok(Self {
            base_url,
            link_host,
            link_path,
            auth_header,
            user_map,
            client,
        })
    }

    /// GET a Jira endpoint as JSON. `Ok(None)` on 404 (callers decide whether
    /// that is benign); any other non-success status is a connector error.
    async fn get(&self, url: &str) -> Result<Option<serde_json::Value>> {
        let resp = self
            .client
            .get(url)
            .header("Authorization", &self.auth_header)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| AsyncError::Http(format!("jira GET failed: {e}")))?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(AsyncError::Connector(format!(
                "jira returned {status} for {url}"
            )));
        }
        resp.json()
            .await
            .map(Some)
            .map_err(|e| AsyncError::Connector(format!("jira response parse: {e}")))
    }

    /// Fetch one issue by exact key. A 404 means the key-shaped token in the
    /// message was a false positive — not an error, just no item.
    async fn fetch_issue(&self, key: &str, confidence: f32) -> Result<Option<ContextItem>> {
        let url = format!(
            "{}/rest/api/3/issue/{key}?fields=summary,status,assignee",
            self.base_url
        );
        match self.get(&url).await? {
            Some(raw) => {
                let issue: Issue = serde_json::from_value(raw)
                    .map_err(|e| AsyncError::Connector(format!("jira issue {key}: {e}")))?;
                Ok(Some(issue_item(&self.base_url, key, &issue, confidence)))
            }
            None => {
                tracing::debug!(key, "jira: issue key not found, treating as false positive");
                Ok(None)
            }
        }
    }

    /// Enrich one linked issue.
    ///
    /// Never returns an error: the pipeline discards a connector's whole
    /// result on `Err`, so a project we cannot read (403) or a momentary API
    /// failure must cost the message nothing but this one item.
    async fn fetch_link(&self, key: &str) -> Option<ContextItem> {
        match self.fetch_issue(key, LINK_CONFIDENCE).await {
            Ok(item) => item,
            Err(e) => {
                tracing::debug!(key, error = %e, "jira: link enrichment failed, skipping");
                None
            }
        }
    }

    /// Resolve a vague reference by searching the author's open issues,
    /// most recently updated first. An unmapped author yields no items.
    async fn search_assigned(&self, query: &ResolveQuery) -> Result<Vec<ContextItem>> {
        let Some(account_id) = self.user_map.get(&query.author.id) else {
            tracing::debug!(author = %query.author.id, "jira: author has no accountId mapping");
            return Ok(Vec::new());
        };
        let jql = build_jql(account_id);
        let url = format!(
            "{}/rest/api/3/search?jql={}&maxResults=5&fields=summary,status",
            self.base_url,
            urlencoding::encode(&jql)
        );
        let Some(raw) = self.get(&url).await? else {
            return Ok(Vec::new());
        };
        let resp: SearchResponse = serde_json::from_value(raw)
            .map_err(|e| AsyncError::Connector(format!("jira search parse: {e}")))?;
        Ok(score_search(&self.base_url, &resp.issues, &query.text))
    }
}

#[async_trait]
impl ConnectorPlugin for JiraConnector {
    fn info(&self) -> PluginInfo {
        PluginInfo::new(
            "jira",
            "Jira",
            env!("CARGO_PKG_VERSION"),
            PluginKind::Connector,
        )
    }

    async fn resolve(&self, query: &ResolveQuery) -> Result<Vec<ContextItem>> {
        let mut items = Vec::new();
        // One lookup per issue key, whichever path found it first. Links come
        // first: they are exact, so their key wins the slot at 0.99.
        let mut seen: HashSet<String> = HashSet::new();

        for raw in query.refs.iter().filter_map(|r| r.url.as_deref()) {
            // A URL on someone else's host is not ours: no item, no error.
            let Some(key) = match_url(&self.link_host, &self.link_path, raw) else {
                continue;
            };
            if !seen.insert(key.clone()) {
                continue;
            }
            if let Some(item) = self.fetch_link(&key).await {
                items.push(item);
            }
        }

        for r in query.refs.iter().filter(|r| !r.is_link()) {
            if let Some(key) = r.key.as_deref() {
                if is_issue_key(key) && seen.insert(key.to_string()) {
                    if let Some(item) = self.fetch_issue(key, KEY_CONFIDENCE).await? {
                        items.push(item);
                    }
                }
            }
        }

        // One assignee search covers every vague task/issue reference.
        let wants_inference = query.refs.iter().any(|r| {
            !r.is_link()
                && r.key.is_none()
                && matches!(r.kind, ArtifactKind::Task | ArtifactKind::Issue)
        });
        if wants_inference {
            items.extend(self.search_assigned(query).await?);
        }

        Ok(dedupe_by_url(items))
    }

    async fn health(&self) -> Result<()> {
        let url = format!("{}/rest/api/3/myself", self.base_url);
        match self.get(&url).await? {
            Some(_) => Ok(()),
            None => Err(AsyncError::Connector(
                "jira /rest/api/3/myself returned 404".into(),
            )),
        }
    }
}

// ── Wire shapes (subset of the Jira v3 payloads we request) ───────────────

#[derive(Debug, Default, Deserialize)]
struct Issue {
    #[serde(default)]
    fields: IssueFields,
}

#[derive(Debug, Default, Deserialize)]
struct IssueFields {
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    status: Option<Status>,
    #[serde(default)]
    assignee: Option<Assignee>,
}

#[derive(Debug, Deserialize)]
struct Status {
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "statusCategory", default)]
    status_category: Option<StatusCategory>,
}

#[derive(Debug, Deserialize)]
struct StatusCategory {
    #[serde(default)]
    key: Option<String>,
}

/// Only the display name is read; account ids identify, they do not inform.
#[derive(Debug, Deserialize)]
struct Assignee {
    #[serde(rename = "displayName", default)]
    display_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SearchResponse {
    #[serde(default)]
    issues: Vec<SearchIssue>,
}

#[derive(Debug, Deserialize)]
struct SearchIssue {
    key: String,
    #[serde(default)]
    fields: IssueFields,
}

// ── Pure helpers (unit-tested without HTTP) ───────────────────────────────

/// Full-match check for `[A-Z][A-Z0-9]+-\d+`: an uppercase project key of at
/// least two characters, a dash, and a purely numeric issue number.
fn is_issue_key(s: &str) -> bool {
    let Some((project, number)) = s.split_once('-') else {
        return false;
    };
    project.len() >= 2
        && project
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_uppercase())
        && project
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        && !number.is_empty()
        && number.chars().all(|c| c.is_ascii_digit())
}

/// The `host[:port]` of a URL, lower-cased with a leading `www.` dropped.
/// `Url::port` is `None` for a scheme's default port, so `https://x.example`
/// and `https://x.example:443` compare equal.
fn url_authority(url: &Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

/// Claim a URL if it names an issue on our Jira site, returning its key.
///
/// Two shapes are accepted, both only on `host` and under `path_prefix`:
/// - `…/browse/{KEY}` — the canonical issue permalink, with any trailing
///   segments, query or fragment;
/// - any path carrying `?selectedIssue={KEY}` — the board and backlog routes
///   (`/jira/software/projects/EVER/boards/1/issues?selectedIssue=EVER-3`,
///   `/secure/RapidBoard.jspa?…`) differ across Jira versions, so the query
///   parameter is matched rather than the route.
///
/// Keys are upper-cased before validation: Jira treats them case-insensitively
/// and redirects `/browse/ever-123`. Anything else yields `None` — the caller
/// treats that as "not ours" and ignores it silently.
fn match_url(host: &str, path_prefix: &str, raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if url_authority(&url)? != host {
        return None;
    }
    let path = url.path();
    let path = if path_prefix.is_empty() {
        path
    } else {
        // `/jira` must not match `/jiraboard`.
        let rest = path.strip_prefix(path_prefix)?;
        if !rest.is_empty() && !rest.starts_with('/') {
            return None;
        }
        rest
    };

    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if let ["browse", key, ..] = segments.as_slice() {
        if let Some(key) = issue_key_of(key) {
            return Some(key);
        }
    }
    url.query_pairs()
        .find(|(name, _)| name == "selectedIssue")
        .and_then(|(_, value)| issue_key_of(&value))
}

/// Upper-case a candidate and return it only if it is a real issue key.
fn issue_key_of(candidate: &str) -> Option<String> {
    let key = candidate.to_ascii_uppercase();
    is_issue_key(&key).then_some(key)
}

/// Best-first, one item per issue. The same issue reached from a link and
/// from prose is one context line, kept at the higher confidence.
fn dedupe_by_url(mut items: Vec<ContextItem>) -> Vec<ContextItem> {
    items.sort_by(|a, b| b.confidence.total_cmp(&a.confidence));
    let mut seen: HashSet<String> = HashSet::new();
    items.retain(|item| seen.insert(item.url.clone()));
    items
}

/// JQL for "the author's most recently updated, not-yet-done issues".
/// Kept raw here; the caller percent-encodes it into the query string.
fn build_jql(account_id: &str) -> String {
    format!("assignee = \"{account_id}\" AND statusCategory != Done ORDER BY updated DESC")
}

/// Build the context item for a single-issue lookup (exact key or link).
fn issue_item(base_url: &str, key: &str, issue: &Issue, confidence: f32) -> ContextItem {
    let summary = issue.fields.summary.as_deref().unwrap_or("(no summary)");
    ContextItem {
        source: "jira".to_string(),
        kind: ArtifactKind::Issue,
        title: format!("{key} — {summary}"),
        // Canonical permalink, not the URL as posted: a board link and a
        // `/browse/` link to the same issue must dedupe to one item.
        url: format!("{base_url}/browse/{key}"),
        status: status_line(&issue.fields),
        snippet: String::new(),
        confidence,
    }
}

/// Status name, plus the assignee's display name when the payload carries
/// one — "In Progress" answers *what*, the name answers *who*.
fn status_line(fields: &IssueFields) -> String {
    let status = fields
        .status
        .as_ref()
        .and_then(|s| s.name.clone())
        .unwrap_or_default();
    match fields
        .assignee
        .as_ref()
        .and_then(|a| a.display_name.as_deref())
        .filter(|n| !n.is_empty())
    {
        Some(name) if status.is_empty() => name.to_string(),
        Some(name) => format!("{status} · {name}"),
        None => status,
    }
}

/// Jira's status category key for the "In Progress" bucket is "indeterminate".
fn is_in_progress(fields: &IssueFields) -> bool {
    let Some(status) = &fields.status else {
        return false;
    };
    if let Some(key) = status
        .status_category
        .as_ref()
        .and_then(|c| c.key.as_deref())
    {
        return key == "indeterminate";
    }
    status
        .name
        .as_deref()
        .is_some_and(|n| n.eq_ignore_ascii_case("in progress"))
}

/// Score assignee-search results, best-first. The API already returns
/// `updated DESC`, so rank doubles as a recency signal; summary-token overlap
/// with the message text nudges topical matches up. Exactly one in-progress
/// issue is a strong "this is what they meant" signal (0.8); every other
/// inferred match stays at or below 0.7.
fn score_search(base_url: &str, issues: &[SearchIssue], query_text: &str) -> Vec<ContextItem> {
    let in_progress: Vec<usize> = issues
        .iter()
        .enumerate()
        .filter(|(_, issue)| is_in_progress(&issue.fields))
        .map(|(rank, _)| rank)
        .collect();
    let sole_in_progress = (in_progress.len() == 1).then(|| in_progress[0]);

    let query_tokens = tokens(query_text);
    let mut items: Vec<ContextItem> = issues
        .iter()
        .enumerate()
        .map(|(rank, issue)| {
            let summary = issue.fields.summary.as_deref().unwrap_or("(no summary)");
            let confidence = if sole_in_progress == Some(rank) {
                SOLE_IN_PROGRESS_CONFIDENCE
            } else {
                let recency = 0.5 - 0.05 * rank as f32;
                let overlap = 0.2 * overlap_ratio(summary, &query_tokens);
                (recency + overlap).clamp(0.05, INFERRED_CONFIDENCE_CAP)
            };
            ContextItem {
                source: "jira".to_string(),
                kind: ArtifactKind::Issue,
                title: format!("{} — {summary}", issue.key),
                url: format!("{base_url}/browse/{}", issue.key),
                status: status_line(&issue.fields),
                snippet: String::new(),
                confidence,
            }
        })
        .collect();
    items.sort_by(|a, b| b.confidence.total_cmp(&a.confidence));
    items
}

/// Lowercased alphanumeric tokens of length ≥ 3 (crude but dependency-free).
fn tokens(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() >= 3)
        .map(|t| t.to_ascii_lowercase())
        .collect()
}

/// Fraction of the summary's tokens that also appear in the message.
fn overlap_ratio(summary: &str, query_tokens: &HashSet<String>) -> f32 {
    let summary_tokens = tokens(summary);
    if summary_tokens.is_empty() {
        return 0.0;
    }
    let hits = summary_tokens
        .iter()
        .filter(|t| query_tokens.contains(*t))
        .count();
    hits as f32 / summary_tokens.len() as f32
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::{ExtractedRef, UserRef};

    const CLOUD_HOST: &str = "yourorg.atlassian.net";

    #[test]
    fn jql_builder_output() {
        assert_eq!(
            build_jql("5b10ac8d82e05b22cc7d4ef5"),
            "assignee = \"5b10ac8d82e05b22cc7d4ef5\" AND statusCategory != Done \
             ORDER BY updated DESC"
        );
    }

    #[test]
    fn jql_urlencodes_into_query_string() {
        let encoded = urlencoding::encode(&build_jql("abc")).into_owned();
        assert!(encoded.starts_with("assignee%20%3D%20%22abc%22"));
        assert!(!encoded.contains(' '));
        assert!(!encoded.contains('"'));
    }

    #[test]
    fn issue_key_accepts_real_keys() {
        assert!(is_issue_key("EVER-123"));
        assert!(is_issue_key("AB2-1"));
        assert!(is_issue_key("GAUZY-9999"));
    }

    #[test]
    fn issue_key_rejects_noise() {
        assert!(!is_issue_key("A-1b")); // one-letter project, non-numeric tail
        assert!(!is_issue_key("A-1")); // project key too short
        assert!(!is_issue_key("ever-123")); // lowercase
        assert!(!is_issue_key("1B-12")); // must start with a letter
        assert!(!is_issue_key("EVER-")); // no number
        assert!(!is_issue_key("EVER123")); // no dash
        assert!(!is_issue_key("AB-CD-12")); // non-numeric middle segment
    }

    #[test]
    fn issue_fixture_parses_into_context_item() {
        let raw = serde_json::json!({
            "key": "EVER-123",
            "fields": {
                "summary": "Fix the digest scheduler",
                "status": {
                    "name": "In Progress",
                    "statusCategory": { "key": "indeterminate" }
                },
                "assignee": { "accountId": "5b10ac8d82e05b22cc7d4ef5" }
            }
        });
        let issue: Issue = serde_json::from_value(raw).unwrap();
        let item = issue_item(
            "https://yourorg.atlassian.net",
            "EVER-123",
            &issue,
            KEY_CONFIDENCE,
        );
        assert_eq!(item.source, "jira");
        assert_eq!(item.kind, ArtifactKind::Issue);
        assert_eq!(item.title, "EVER-123 — Fix the digest scheduler");
        assert_eq!(item.url, "https://yourorg.atlassian.net/browse/EVER-123");
        assert_eq!(item.status, "In Progress");
        assert!((item.confidence - 0.95).abs() < f32::EPSILON);
    }

    #[test]
    fn linked_issue_carries_status_assignee_and_full_confidence() {
        let raw = serde_json::json!({
            "key": "EVER-123",
            "fields": {
                "summary": "Fix the digest scheduler",
                "status": {
                    "name": "In Review",
                    "statusCategory": { "key": "indeterminate" }
                },
                "assignee": {
                    "accountId": "5b10ac8d82e05b22cc7d4ef5",
                    "displayName": "Ruslan Konviser"
                }
            }
        });
        let issue: Issue = serde_json::from_value(raw).unwrap();
        let item = issue_item(
            "https://yourorg.atlassian.net",
            "EVER-123",
            &issue,
            LINK_CONFIDENCE,
        );
        assert_eq!(item.title, "EVER-123 — Fix the digest scheduler");
        assert_eq!(item.status, "In Review · Ruslan Konviser");
        assert_eq!(item.url, "https://yourorg.atlassian.net/browse/EVER-123");
        assert!((item.confidence - 0.99).abs() < f32::EPSILON);
    }

    #[test]
    fn status_line_degrades_field_by_field() {
        let none = IssueFields::default();
        assert_eq!(status_line(&none), "");

        let assignee_only: Issue = serde_json::from_value(serde_json::json!({
            "fields": { "assignee": { "displayName": "Ada Lovelace" } }
        }))
        .unwrap();
        assert_eq!(status_line(&assignee_only.fields), "Ada Lovelace");

        let blank_name: Issue = serde_json::from_value(serde_json::json!({
            "fields": {
                "status": { "name": "To Do" },
                "assignee": { "displayName": "" }
            }
        }))
        .unwrap();
        assert_eq!(status_line(&blank_name.fields), "To Do");
    }

    #[test]
    fn link_matcher_accepts_browse_and_board_urls() {
        assert_eq!(
            match_url(
                CLOUD_HOST,
                "",
                "https://yourorg.atlassian.net/browse/EVER-123"
            ),
            Some("EVER-123".to_string())
        );
        // Case, `www.`, default port, query and fragment do not change the key.
        for raw in [
            "https://www.yourorg.atlassian.net/browse/ever-123",
            "https://yourorg.atlassian.net:443/browse/EVER-123",
            "https://yourorg.atlassian.net/browse/EVER-123?focusedCommentId=1",
            "https://yourorg.atlassian.net/browse/EVER-123#comment-1",
            "http://yourorg.atlassian.net/browse/EVER-123",
        ] {
            assert_eq!(
                match_url(CLOUD_HOST, "", raw),
                Some("EVER-123".to_string()),
                "{raw}"
            );
        }
        // Board / backlog routes name the issue in the query string instead.
        assert_eq!(
            match_url(
                CLOUD_HOST,
                "",
                "https://yourorg.atlassian.net/jira/software/projects/EVER/boards/1/issues/?selectedIssue=EVER-7"
            ),
            Some("EVER-7".to_string())
        );
        assert_eq!(
            match_url(
                CLOUD_HOST,
                "",
                "https://yourorg.atlassian.net/secure/RapidBoard.jspa?rapidView=1&selectedIssue=EVER-7"
            ),
            Some("EVER-7".to_string())
        );
    }

    #[test]
    fn link_matcher_rejects_other_hosts_and_paths() {
        for raw in [
            "https://github.com/ever-co/ever-async/pull/7",
            "https://otherorg.atlassian.net/browse/EVER-123",
            "https://yourorg.atlassian.net.evil.example/browse/EVER-123",
            "https://yourorg.atlassian.net/browse/notakey",
            "https://yourorg.atlassian.net/browse/",
            "https://yourorg.atlassian.net/jira/software/projects/EVER/boards/1",
            "https://yourorg.atlassian.net/",
            "ftp://yourorg.atlassian.net/browse/EVER-123",
        ] {
            assert!(match_url(CLOUD_HOST, "", raw).is_none(), "{raw}");
        }
    }

    #[test]
    fn link_matcher_never_panics_on_malformed_input() {
        for raw in [
            "",
            "   ",
            "not a url",
            "https://",
            "http:///browse/EVER-1",
            "javascript:alert(1)",
            "https://yourorg.atlassian.net/browse/%%%",
        ] {
            assert!(match_url(CLOUD_HOST, "", raw).is_none(), "{raw}");
        }
    }

    #[test]
    fn link_matcher_honours_a_server_path_prefix() {
        let host = "jira.corp.example";
        assert_eq!(
            match_url(
                host,
                "/jira",
                "https://jira.corp.example/jira/browse/EVER-9"
            ),
            Some("EVER-9".to_string())
        );
        // Same host, outside the mount point — and a prefix that is only a
        // string prefix ("/jiraboard") must not match.
        assert!(match_url(host, "/jira", "https://jira.corp.example/browse/EVER-9").is_none());
        assert!(match_url(
            host,
            "/jira",
            "https://jira.corp.example/jiraboard/browse/EVER-9"
        )
        .is_none());
    }

    fn search_fixture(first_status: (&str, &str), second_status: (&str, &str)) -> SearchResponse {
        serde_json::from_value(serde_json::json!({
            "issues": [
                {
                    "key": "EVER-7",
                    "fields": {
                        "summary": "Ship the digest scheduler",
                        "status": {
                            "name": first_status.0,
                            "statusCategory": { "key": first_status.1 }
                        }
                    }
                },
                {
                    "key": "EVER-9",
                    "fields": {
                        "summary": "Refactor storage layer",
                        "status": {
                            "name": second_status.0,
                            "statusCategory": { "key": second_status.1 }
                        }
                    }
                }
            ]
        }))
        .unwrap()
    }

    #[test]
    fn sole_in_progress_issue_gets_top_confidence() {
        let resp = search_fixture(("In Progress", "indeterminate"), ("To Do", "new"));
        let items = score_search(
            "https://x.atlassian.net",
            &resp.issues,
            "finished my last task",
        );
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "EVER-7 — Ship the digest scheduler");
        assert_eq!(items[0].url, "https://x.atlassian.net/browse/EVER-7");
        assert_eq!(items[0].status, "In Progress");
        assert!((items[0].confidence - 0.8).abs() < f32::EPSILON);
        assert!(items[1].confidence <= 0.7);
    }

    #[test]
    fn multiple_in_progress_caps_all_at_0_7() {
        let resp = search_fixture(
            ("In Progress", "indeterminate"),
            ("In Progress", "indeterminate"),
        );
        let items = score_search("https://x.atlassian.net", &resp.issues, "my last task");
        assert!(items.iter().all(|i| i.confidence <= 0.7));
    }

    #[test]
    fn summary_overlap_outranks_pure_recency() {
        // Neither issue is in progress, so scoring is recency + overlap only;
        // full token overlap on the older issue should lift it past rank 0.
        let resp = serde_json::from_value::<SearchResponse>(serde_json::json!({
            "issues": [
                {
                    "key": "EVER-1",
                    "fields": {
                        "summary": "Quarterly planning notes",
                        "status": { "name": "To Do", "statusCategory": { "key": "new" } }
                    }
                },
                {
                    "key": "EVER-2",
                    "fields": {
                        "summary": "Payment gateway retries",
                        "status": { "name": "To Do", "statusCategory": { "key": "new" } }
                    }
                }
            ]
        }))
        .unwrap();
        let items = score_search(
            "https://x.atlassian.net",
            &resp.issues,
            "wrapped up the payment gateway retries work",
        );
        assert_eq!(items[0].title, "EVER-2 — Payment gateway retries");
        assert!(items[0].confidence > items[1].confidence);
        assert!(items[0].confidence <= 0.7);
    }

    #[test]
    fn dedupe_keeps_one_item_per_issue_at_the_higher_confidence() {
        let make = |confidence: f32| ContextItem {
            source: "jira".into(),
            kind: ArtifactKind::Issue,
            title: "EVER-123 — Fix the digest scheduler".into(),
            url: "https://yourorg.atlassian.net/browse/EVER-123".into(),
            status: "In Review".into(),
            snippet: String::new(),
            confidence,
        };
        let items = dedupe_by_url(vec![make(KEY_CONFIDENCE), make(LINK_CONFIDENCE)]);
        assert_eq!(items.len(), 1);
        assert!((items[0].confidence - LINK_CONFIDENCE).abs() < f32::EPSILON);
    }

    fn test_connector(env_key: &str) -> JiraConnector {
        std::env::set_var(env_key, "sekrit-token");
        let section: PluginSection = ever_async_core::toml::from_str(&format!(
            r#"
                base_url = "https://yourorg.atlassian.net"
                email = "bot@yourorg.com"
                api_token_env = "{env_key}"
            "#
        ))
        .unwrap();
        JiraConnector::from_config(&section).unwrap()
    }

    #[test]
    fn from_config_builds_auth_header_user_map_and_link_authority() {
        std::env::set_var("JIRA_TEST_TOKEN_1F9A", "sekrit-token");
        let section: PluginSection = ever_async_core::toml::from_str(
            r#"
                base_url = "https://yourorg.atlassian.net/"
                email = "bot@yourorg.com"
                api_token_env = "JIRA_TEST_TOKEN_1F9A"

                [user_map]
                U0123ABC = "5b10ac8d82e05b22cc7d4ef5"
            "#,
        )
        .unwrap();
        let connector = JiraConnector::from_config(&section).unwrap();
        assert_eq!(connector.base_url, "https://yourorg.atlassian.net");
        assert_eq!(connector.link_host, CLOUD_HOST);
        assert_eq!(connector.link_path, "");
        assert_eq!(
            connector.user_map.get("U0123ABC").map(String::as_str),
            Some("5b10ac8d82e05b22cc7d4ef5")
        );
        assert_eq!(
            connector.auth_header,
            format!("Basic {}", BASE64.encode("bot@yourorg.com:sekrit-token"))
        );
    }

    #[test]
    fn from_config_missing_base_url_is_a_config_error() {
        let section: PluginSection =
            ever_async_core::toml::from_str(r#"email = "bot@yourorg.com""#).unwrap();
        assert!(matches!(
            JiraConnector::from_config(&section),
            Err(AsyncError::Config(_))
        ));
    }

    #[test]
    fn from_config_unparseable_base_url_is_a_config_error() {
        std::env::set_var("JIRA_TEST_TOKEN_2B7C", "sekrit-token");
        let section: PluginSection = ever_async_core::toml::from_str(
            r#"
                base_url = "not a url"
                email = "bot@yourorg.com"
                api_token_env = "JIRA_TEST_TOKEN_2B7C"
            "#,
        )
        .unwrap();
        assert!(matches!(
            JiraConnector::from_config(&section),
            Err(AsyncError::Config(_))
        ));
    }

    #[tokio::test]
    async fn links_on_other_hosts_resolve_to_nothing_without_a_request() {
        let connector = test_connector("JIRA_TEST_TOKEN_3D8E");
        let query = ResolveQuery {
            connection_id: None,
            tenant: "default".into(),
            channel: "slack".into(),
            workspace: "T1".into(),
            author: UserRef {
                id: "U_UNMAPPED".into(),
                display_name: String::new(),
                is_bot: false,
            },
            text: "see https://github.com/ever-co/ever-async/pull/7".into(),
            refs: vec![
                ExtractedRef::link("https://github.com/ever-co/ever-async/pull/7"),
                ExtractedRef::link("https://app.gauzy.co/#/pages/tasks/dashboard"),
                ExtractedRef::link("nonsense"),
            ],
            conversation: "C1".into(),
        };
        // No Jira URL and no prose key: completes without touching the API.
        let items = connector.resolve(&query).await.unwrap();
        assert!(items.is_empty());
    }

    #[tokio::test]
    async fn a_vague_ref_from_an_unmapped_author_resolves_to_nothing() {
        let connector = test_connector("JIRA_TEST_TOKEN_4E9F");
        let query = ResolveQuery {
            connection_id: None,
            tenant: "default".into(),
            channel: "slack".into(),
            workspace: "T1".into(),
            author: UserRef {
                id: "U_UNMAPPED".into(),
                display_name: String::new(),
                is_bot: false,
            },
            text: "finished my last task".into(),
            refs: vec![ExtractedRef::phrase(
                ArtifactKind::Task,
                "my last task",
                None,
            )],
            conversation: "C1".into(),
        };
        let items = connector.resolve(&query).await.unwrap();
        assert!(items.is_empty());
    }
}
