//! GitHub connector — resolves pull-request references ("the PR", "PR #482")
//! into concrete open pull requests via the GitHub search API, biased toward
//! the message author's most recently updated work.
//!
//! Configuration (`[connectors.github]`):
//! - `token_env` — name of the env var holding the API token (required)
//! - `api_base`  — API root, default `https://api.github.com`
//! - `org`       — optional org login used to scope searches
//! - `[connectors.github.user_map]` — chat user id → GitHub login; authors
//!   without a mapping resolve to nothing (a normal answer, not an error).

use std::collections::{HashMap, HashSet};

use ever_async_core::async_trait;
use ever_async_core::{
    section_secret, section_str, ArtifactKind, AsyncError, ConnectorPlugin, ContextItem,
    ExtractedRef, PluginInfo, PluginKind, PluginSection, ResolveQuery, Result,
};

/// Pinned GitHub REST API version (sent on every request).
const API_VERSION: &str = "2022-11-28";
/// Candidates fetched per search; recency-ranked, plenty for one message.
const PER_PAGE: u32 = 5;
/// Confidence when a ref carried the exact PR number.
const KEYED_CONFIDENCE: f32 = 0.95;
/// Confidence when the author has exactly one open PR.
const SINGLE_CONFIDENCE: f32 = 0.85;
/// Cap for the top pick among multiple candidates.
const MULTI_TOP_MAX: f32 = 0.75;
/// Base for the top pick among multiple candidates, raised by token overlap.
const MULTI_TOP_BASE: f32 = 0.6;

/// GitHub [`ConnectorPlugin`]: answers PR refs (and non-Jira issue refs)
/// by searching the author's open pull requests.
pub struct GithubConnector {
    token: String,
    /// API root without trailing slash.
    api_base: String,
    /// Optional org login; when set, searches carry `org:{login}`.
    org: Option<String>,
    /// Chat user id → GitHub login.
    user_map: HashMap<String, String>,
    client: reqwest::Client,
}

impl GithubConnector {
    /// Build from the `[connectors.github]` section. The token comes via
    /// `token_env` indirection ([`section_secret`]); `api_base` defaults to
    /// the public API; `user_map` is a nested table of chat id → login.
    pub fn from_config(section: &PluginSection) -> Result<Self> {
        let token = section_secret(section, "token")?;
        let api_base = section_str(section, "api_base")
            .unwrap_or_else(|| "https://api.github.com".to_string())
            .trim_end_matches('/')
            .to_string();
        let org = section_str(section, "org");

        let mut user_map = HashMap::new();
        if let Some(table) = section.get("user_map").and_then(|v| v.as_table()) {
            for (chat_id, login) in table {
                if let Some(login) = login.as_str() {
                    user_map.insert(chat_id.clone(), login.to_string());
                }
            }
        }

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .map_err(|e| AsyncError::Http(format!("build http client: {e}")))?;

        Ok(Self {
            token,
            api_base,
            org,
            user_map,
            client,
        })
    }

    /// GET with the auth + protocol headers GitHub requires.
    fn get(&self, url: &str) -> reqwest::RequestBuilder {
        self.client
            .get(url)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("User-Agent", "ever-async")
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", API_VERSION)
    }

    /// Search the author's open PRs, most recently updated first.
    async fn search_open_prs(&self, login: &str) -> Result<Vec<SearchHit>> {
        let mut q = format!(
            "type:pr+author:{}+is:open+sort:updated",
            urlencoding::encode(login)
        );
        if let Some(org) = &self.org {
            q.push_str("+org:");
            q.push_str(&urlencoding::encode(org));
        }
        let url = format!(
            "{}/search/issues?q={}&per_page={}",
            self.api_base, q, PER_PAGE
        );

        let resp = self
            .get(&url)
            .send()
            .await
            .map_err(|e| AsyncError::Http(format!("github search: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(AsyncError::Connector(format!(
                "github search returned {status}"
            )));
        }
        let parsed: SearchResponse = resp
            .json()
            .await
            .map_err(|e| AsyncError::Connector(format!("github search body: {e}")))?;
        Ok(parsed.items)
    }
}

#[async_trait]
impl ConnectorPlugin for GithubConnector {
    fn info(&self) -> PluginInfo {
        PluginInfo {
            id: "github".to_string(),
            name: "GitHub".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            kind: PluginKind::Connector,
        }
    }

    async fn resolve(&self, query: &ResolveQuery) -> Result<Vec<ContextItem>> {
        let relevant: Vec<ExtractedRef> = query
            .refs
            .iter()
            .filter(|r| handles_ref(r))
            .cloned()
            .collect();
        if relevant.is_empty() {
            return Ok(Vec::new());
        }
        let Some(login) = self.user_map.get(&query.author.id) else {
            tracing::debug!(author = %query.author.id, "github: author not in user_map, skipping");
            return Ok(Vec::new());
        };
        let hits = self.search_open_prs(login).await?;
        if hits.is_empty() {
            return Ok(Vec::new());
        }
        Ok(select_items(&hits, &relevant, &query.text))
    }

    async fn health(&self) -> Result<()> {
        let url = format!("{}/rate_limit", self.api_base);
        let resp = self
            .get(&url)
            .send()
            .await
            .map_err(|e| AsyncError::Http(format!("github rate_limit: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(AsyncError::Connector(format!(
                "github rate_limit returned {status}"
            )));
        }
        Ok(())
    }
}

/// One item of a `/search/issues` response (PRs included).
#[derive(Debug, serde::Deserialize)]
struct SearchHit {
    number: u64,
    title: String,
    html_url: String,
    state: String,
    #[serde(default)]
    draft: bool,
}

#[derive(Debug, serde::Deserialize)]
struct SearchResponse {
    #[serde(default)]
    items: Vec<SearchHit>,
}

/// Which extracted refs this connector answers: pull requests always,
/// issues only when they lack a Jira-style key — `ABC-123` belongs to Jira.
fn handles_ref(r: &ExtractedRef) -> bool {
    match r.kind {
        ArtifactKind::PullRequest => true,
        ArtifactKind::Issue => !r.key.as_deref().is_some_and(is_jira_key),
        _ => false,
    }
}

/// True for Jira-style issue keys (`[A-Z]+-\d+`).
fn is_jira_key(key: &str) -> bool {
    match key.split_once('-') {
        Some((project, number)) => {
            !project.is_empty()
                && project.bytes().all(|b| b.is_ascii_uppercase())
                && !number.is_empty()
                && number.bytes().all(|b| b.is_ascii_digit())
        }
        None => false,
    }
}

/// Lowercased word tokens of `text`; words shorter than 3 chars carry no
/// signal ("pr", "at", "to") and are dropped.
fn tokens(text: &str) -> HashSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() >= 3)
        .map(str::to_string)
        .collect()
}

/// Rank hit titles for a vague reference, best first. Score = recency
/// (1/rank — GitHub returns most-recently-updated first) + title-token
/// overlap with the message text. Returns `(index, overlap)` pairs.
fn rank_hits(titles: &[&str], query_text: &str) -> Vec<(usize, usize)> {
    let query_tokens = tokens(query_text);
    let mut scored: Vec<(usize, usize, f32)> = titles
        .iter()
        .enumerate()
        .map(|(i, title)| {
            let overlap = tokens(title).intersection(&query_tokens).count();
            (i, overlap, 1.0 / (i as f32 + 1.0) + overlap as f32)
        })
        .collect();
    scored.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
    scored
        .into_iter()
        .map(|(i, overlap, _)| (i, overlap))
        .collect()
}

/// Confidence for a vague-reference pick: a single open PR is a strong bet;
/// among multiple candidates the top hit starts at the base and earns up to
/// the cap through title-token overlap.
fn vague_confidence(hit_count: usize, overlap: usize) -> f32 {
    if hit_count == 1 {
        SINGLE_CONFIDENCE
    } else {
        (MULTI_TOP_BASE + 0.05 * overlap as f32).min(MULTI_TOP_MAX)
    }
}

/// Map search hits + already-filtered refs to context items, best-first.
/// Keyed refs pin their exact PR number; at most one additional item is
/// added for vague refs, scored by recency + title overlap.
fn select_items(hits: &[SearchHit], refs: &[ExtractedRef], text: &str) -> Vec<ContextItem> {
    let mut items = Vec::new();
    let mut used: HashSet<u64> = HashSet::new();

    for r in refs {
        let Some(number) = r.key.as_deref().and_then(|k| k.parse::<u64>().ok()) else {
            continue;
        };
        if let Some(hit) = hits.iter().find(|h| h.number == number) {
            if used.insert(hit.number) {
                items.push(to_context_item(hit, KEYED_CONFIDENCE));
            }
        }
    }

    if refs.iter().any(|r| r.key.is_none()) {
        let titles: Vec<&str> = hits.iter().map(|h| h.title.as_str()).collect();
        if let Some(&(best, overlap)) = rank_hits(&titles, text).first() {
            let hit = &hits[best];
            if used.insert(hit.number) {
                items.push(to_context_item(hit, vague_confidence(hits.len(), overlap)));
            }
        }
    }

    items.sort_by(|a, b| {
        b.confidence
            .partial_cmp(&a.confidence)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    items
}

fn to_context_item(hit: &SearchHit, confidence: f32) -> ContextItem {
    let status = if hit.draft {
        format!("{} · draft", hit.state)
    } else {
        hit.state.clone()
    };
    ContextItem {
        source: "github".to_string(),
        kind: ArtifactKind::PullRequest,
        title: hit.title.clone(),
        url: hit.html_url.clone(),
        status,
        snippet: String::new(),
        confidence,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::{toml, UserRef};

    const FIXTURE: &str = r#"{
        "total_count": 2,
        "incomplete_results": false,
        "items": [
            {
                "number": 482,
                "title": "Add retry logic to the payments worker",
                "html_url": "https://github.com/ever-co/ever-gauzy/pull/482",
                "state": "open",
                "draft": false,
                "updated_at": "2026-08-06T10:00:00Z"
            },
            {
                "number": 471,
                "title": "Fix flaky e2e login spec",
                "html_url": "https://github.com/ever-co/ever-gauzy/pull/471",
                "state": "open",
                "draft": true,
                "updated_at": "2026-08-05T09:00:00Z"
            }
        ]
    }"#;

    fn fixture_hits() -> Vec<SearchHit> {
        serde_json::from_str::<SearchResponse>(FIXTURE)
            .unwrap()
            .items
    }

    fn vague_pr_ref() -> ExtractedRef {
        ExtractedRef {
            kind: ArtifactKind::PullRequest,
            phrase: "the PR".into(),
            key: None,
        }
    }

    #[test]
    fn fixture_parses_into_context_items() {
        let hits = fixture_hits();
        assert_eq!(hits.len(), 2);

        let item = to_context_item(&hits[0], 0.9);
        assert_eq!(item.source, "github");
        assert_eq!(item.kind, ArtifactKind::PullRequest);
        assert_eq!(item.title, "Add retry logic to the payments worker");
        assert_eq!(item.url, "https://github.com/ever-co/ever-gauzy/pull/482");
        assert_eq!(item.status, "open");
        assert_eq!(item.snippet, "");

        let draft = to_context_item(&hits[1], 0.5);
        assert_eq!(draft.status, "open · draft");
    }

    #[test]
    fn keyed_ref_prefers_matching_number() {
        let hits = fixture_hits();
        let refs = vec![ExtractedRef {
            kind: ArtifactKind::PullRequest,
            phrase: "PR #471".into(),
            key: Some("471".into()),
        }];
        let items = select_items(&hits, &refs, "shipped PR #471, please review");
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].url,
            "https://github.com/ever-co/ever-gauzy/pull/471"
        );
        assert!((items[0].confidence - KEYED_CONFIDENCE).abs() < f32::EPSILON);
    }

    #[test]
    fn title_overlap_beats_recency() {
        let titles = [
            "Fix flaky e2e login spec",
            "Add retry logic to the payments worker",
        ];
        let ranked = rank_hits(
            &titles,
            "can someone look at the pr for retry logic in payments?",
        );
        // Index 1 overlaps on retry/logic/payments/the and outranks the
        // more recent index 0, which overlaps on nothing.
        assert_eq!(ranked[0].0, 1);
        assert!(ranked[0].1 >= 3);
    }

    #[test]
    fn tokens_ignore_short_words() {
        let t = tokens("go to PR #42 now-ish");
        assert!(!t.contains("go") && !t.contains("to") && !t.contains("pr") && !t.contains("42"));
        assert!(t.contains("now") && t.contains("ish"));
    }

    #[test]
    fn vague_ref_single_hit_is_confident() {
        let hits: Vec<SearchHit> = fixture_hits().into_iter().take(1).collect();
        let items = select_items(&hits, &[vague_pr_ref()], "I pushed the PR");
        assert_eq!(items.len(), 1);
        assert!((items[0].confidence - SINGLE_CONFIDENCE).abs() < f32::EPSILON);
    }

    #[test]
    fn vague_ref_multiple_hits_caps_confidence() {
        let hits = fixture_hits();
        let items = select_items(
            &hits,
            &[vague_pr_ref()],
            "the payments retry logic pr is ready",
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Add retry logic to the payments worker");
        assert!(items[0].confidence <= MULTI_TOP_MAX + f32::EPSILON);
        assert!(items[0].confidence > MULTI_TOP_BASE);
    }

    #[test]
    fn jira_style_keys_are_skipped() {
        assert!(is_jira_key("EVER-123"));
        assert!(is_jira_key("ABC-1"));
        assert!(!is_jira_key("482"));
        assert!(!is_jira_key("ever-123"));
        assert!(!is_jira_key("EVER-"));
        assert!(!is_jira_key("-123"));

        assert!(!handles_ref(&ExtractedRef {
            kind: ArtifactKind::Issue,
            phrase: "EVER-123".into(),
            key: Some("EVER-123".into()),
        }));
        assert!(handles_ref(&ExtractedRef {
            kind: ArtifactKind::Issue,
            phrase: "issue 482".into(),
            key: Some("482".into()),
        }));
        assert!(handles_ref(&vague_pr_ref()));
        assert!(!handles_ref(&ExtractedRef {
            kind: ArtifactKind::Task,
            phrase: "my task".into(),
            key: None,
        }));
    }

    #[test]
    fn from_config_reads_user_map_and_defaults() {
        std::env::set_var("EVER_ASYNC_GH_TEST_TOKEN", "not-a-real-token");
        let section: PluginSection = toml::from_str(
            "token_env = \"EVER_ASYNC_GH_TEST_TOKEN\"\norg = \"ever-co\"\n\n[user_map]\nU123 = \"evereq\"\n",
        )
        .unwrap();
        let connector = GithubConnector::from_config(&section).unwrap();
        assert_eq!(connector.api_base, "https://api.github.com");
        assert_eq!(connector.org.as_deref(), Some("ever-co"));
        assert_eq!(
            connector.user_map.get("U123").map(String::as_str),
            Some("evereq")
        );
    }

    /// Poll a future that must complete without I/O (no runtime involved).
    fn poll_ready<F: std::future::Future>(fut: F) -> F::Output {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let mut fut = std::pin::pin!(fut);
        match fut.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(v) => v,
            std::task::Poll::Pending => panic!("expected synchronous completion"),
        }
    }

    #[test]
    fn unmapped_author_resolves_to_empty() {
        std::env::set_var("EVER_ASYNC_GH_TEST_TOKEN_2", "not-a-real-token");
        let section: PluginSection =
            toml::from_str("token_env = \"EVER_ASYNC_GH_TEST_TOKEN_2\"\n").unwrap();
        let connector = GithubConnector::from_config(&section).unwrap();
        let query = ResolveQuery {
            author: UserRef {
                id: "U999".into(),
                display_name: String::new(),
                is_bot: false,
            },
            text: "the PR is ready".into(),
            refs: vec![vague_pr_ref()],
            conversation: "C1".into(),
        };
        // Unmapped author short-circuits before any network call.
        let items = poll_ready(connector.resolve(&query)).unwrap();
        assert!(items.is_empty());
    }
}
