//! Jira connector — resolves concrete issue keys (`EVER-123`) and vague
//! "my last task" references into [`ContextItem`]s via the Jira Cloud REST
//! API v3.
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

use std::collections::{HashMap, HashSet};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde::Deserialize;

use ever_async_core::async_trait;
use ever_async_core::{
    section_secret, section_str, ArtifactKind, AsyncError, ConnectorPlugin, ContextItem,
    PluginInfo, PluginKind, PluginSection, ResolveQuery, Result,
};

/// Confidence for an issue fetched by its exact key.
const KEY_CONFIDENCE: f32 = 0.95;
/// Confidence for the author's sole in-progress issue on a vague reference.
const SOLE_IN_PROGRESS_CONFIDENCE: f32 = 0.8;
/// Ceiling for every other inferred (assignee-search) match.
const INFERRED_CONFIDENCE_CAP: f32 = 0.7;

/// Jira Cloud connector: exact-key lookups plus author/recency inference.
pub struct JiraConnector {
    /// Site base URL without a trailing slash ("https://yourorg.atlassian.net").
    base_url: String,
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
    async fn fetch_issue(&self, key: &str) -> Result<Option<ContextItem>> {
        let url = format!(
            "{}/rest/api/3/issue/{key}?fields=summary,status,assignee",
            self.base_url
        );
        match self.get(&url).await? {
            Some(raw) => {
                let issue: Issue = serde_json::from_value(raw)
                    .map_err(|e| AsyncError::Connector(format!("jira issue {key}: {e}")))?;
                Ok(Some(issue_item(&self.base_url, key, &issue)))
            }
            None => {
                tracing::debug!(key, "jira: issue key not found, treating as false positive");
                Ok(None)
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
        PluginInfo {
            id: "jira".to_string(),
            name: "Jira".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            kind: PluginKind::Connector,
        }
    }

    async fn resolve(&self, query: &ResolveQuery) -> Result<Vec<ContextItem>> {
        let mut items = Vec::new();

        // Concrete keys first: exact lookups, deduped.
        let mut seen: HashSet<&str> = HashSet::new();
        for r in &query.refs {
            if let Some(key) = r.key.as_deref() {
                if is_issue_key(key) && seen.insert(key) {
                    if let Some(item) = self.fetch_issue(key).await? {
                        items.push(item);
                    }
                }
            }
        }

        // One assignee search covers every vague task/issue reference.
        let wants_inference = query
            .refs
            .iter()
            .any(|r| r.key.is_none() && matches!(r.kind, ArtifactKind::Task | ArtifactKind::Issue));
        if wants_inference {
            items.extend(self.search_assigned(query).await?);
        }

        items.sort_by(|a, b| b.confidence.total_cmp(&a.confidence));
        Ok(items)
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

/// JQL for "the author's most recently updated, not-yet-done issues".
/// Kept raw here; the caller percent-encodes it into the query string.
fn build_jql(account_id: &str) -> String {
    format!("assignee = \"{account_id}\" AND statusCategory != Done ORDER BY updated DESC")
}

/// Build the context item for an exact-key lookup.
fn issue_item(base_url: &str, key: &str, issue: &Issue) -> ContextItem {
    let summary = issue.fields.summary.as_deref().unwrap_or("(no summary)");
    ContextItem {
        source: "jira".to_string(),
        kind: ArtifactKind::Issue,
        title: format!("{key} — {summary}"),
        url: format!("{base_url}/browse/{key}"),
        status: status_line(&issue.fields),
        snippet: String::new(),
        confidence: KEY_CONFIDENCE,
    }
}

fn status_line(fields: &IssueFields) -> String {
    fields
        .status
        .as_ref()
        .and_then(|s| s.name.clone())
        .unwrap_or_default()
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
        let item = issue_item("https://yourorg.atlassian.net", "EVER-123", &issue);
        assert_eq!(item.source, "jira");
        assert_eq!(item.kind, ArtifactKind::Issue);
        assert_eq!(item.title, "EVER-123 — Fix the digest scheduler");
        assert_eq!(item.url, "https://yourorg.atlassian.net/browse/EVER-123");
        assert_eq!(item.status, "In Progress");
        assert!((item.confidence - 0.95).abs() < f32::EPSILON);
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
    fn from_config_builds_auth_header_and_user_map() {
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
}
