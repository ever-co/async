//! GitHub connector — turns pull-request and issue references into context.
//!
//! Two paths, deliberately separate:
//! - **prose refs** ("the PR", "PR #482") → the search API, biased toward the
//!   message author's most recently updated work, confidence ≤ 0.95;
//! - **links the message already carries** → a direct lookup of that exact
//!   artifact, confidence [`LINK_CONFIDENCE`]. GitHub's own preview shows a
//!   title; this shows whether the PR is merged, still a draft, or waiting on
//!   a review.
//!
//! Configuration (`[connectors.github]`):
//! - `token_env` — name of the env var holding the API token (required)
//! - `api_base`  — API root, default `https://api.github.com`
//! - `host`      — web host claimed for link enrichment, default `github.com`;
//!   set it to the server hostname for GitHub Enterprise
//! - `org`       — optional org login used to scope searches
//! - `[connectors.github.user_map]` — chat user id → GitHub login; authors
//!   without a mapping resolve to nothing (a normal answer, not an error).

use std::collections::{HashMap, HashSet};

use url::Url;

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
/// Confidence for an artifact named by a URL in the message. An exact link
/// is not a guess, so it outranks every inferred match.
const LINK_CONFIDENCE: f32 = 0.99;
/// Web host claimed for link enrichment when the section has no `host`.
const DEFAULT_HOST: &str = "github.com";

/// GitHub [`ConnectorPlugin`]: answers PR refs (and non-Jira issue refs)
/// by searching the author's open pull requests, and enriches GitHub links
/// the message already carries.
pub struct GithubConnector {
    token: String,
    /// API root without trailing slash.
    api_base: String,
    /// Web host claimed by [`match_url`], normalized to `host[:port]`.
    host: String,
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
        let host = normalize_host(
            &section_str(section, "host").unwrap_or_else(|| DEFAULT_HOST.to_string()),
        );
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
            host,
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

    /// Fetch the one artifact a link names.
    ///
    /// Never returns an error: the pipeline discards a connector's whole
    /// result on `Err`, so a repo we cannot read (private → 403/404) or a
    /// momentary API failure must cost the message nothing but this item.
    async fn fetch_link(&self, target: &LinkTarget) -> Option<ContextItem> {
        let endpoint = match target.kind {
            LinkKind::Pull => "pulls",
            LinkKind::Issue => "issues",
        };
        let url = format!(
            "{}/repos/{}/{}/{}/{}",
            self.api_base, target.owner, target.repo, endpoint, target.number
        );
        let resp = match self.get(&url).send().await {
            Ok(resp) => resp,
            Err(e) => {
                tracing::debug!(error = %e, "github: link lookup failed, skipping");
                return None;
            }
        };
        let status = resp.status();
        if !status.is_success() {
            tracing::debug!(
                %status,
                owner = %target.owner,
                repo = %target.repo,
                number = target.number,
                "github: link not readable, skipping"
            );
            return None;
        }
        match resp.json::<ArtifactPayload>().await {
            Ok(payload) => Some(link_item(&self.host, target, &payload)),
            Err(e) => {
                tracing::debug!(error = %e, "github: link payload parse failed, skipping");
                None
            }
        }
    }

    /// Enrich every GitHub link in the query, deduped by artifact.
    async fn resolve_links(&self, query: &ResolveQuery) -> Vec<ContextItem> {
        let mut items = Vec::new();
        let mut seen: HashSet<LinkTarget> = HashSet::new();
        for raw in query.refs.iter().filter_map(|r| r.url.as_deref()) {
            // A URL on someone else's host is not ours: no item, no error.
            let Some(target) = match_url(&self.host, raw) else {
                continue;
            };
            if !seen.insert(target.clone()) {
                continue;
            }
            if let Some(item) = self.fetch_link(&target).await {
                items.push(item);
            }
        }
        items
    }
}

#[async_trait]
impl ConnectorPlugin for GithubConnector {
    fn info(&self) -> PluginInfo {
        PluginInfo::new(
            "github",
            "GitHub",
            env!("CARGO_PKG_VERSION"),
            PluginKind::Connector,
        )
    }

    async fn resolve(&self, query: &ResolveQuery) -> Result<Vec<ContextItem>> {
        // Links first: they are exact, need no user_map, and their higher
        // confidence wins the dedupe against an inferred duplicate.
        let mut items = self.resolve_links(query).await;

        let relevant: Vec<ExtractedRef> = query
            .refs
            .iter()
            .filter(|r| handles_ref(r))
            .cloned()
            .collect();
        if !relevant.is_empty() {
            match self.user_map.get(&query.author.id) {
                Some(login) => {
                    let hits = self.search_open_prs(login).await?;
                    items.extend(select_items(&hits, &relevant, &query.text));
                }
                None => {
                    tracing::debug!(author = %query.author.id, "github: author not in user_map, skipping")
                }
            }
        }

        Ok(dedupe_by_url(items))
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

/// A single-artifact payload (`/repos/{o}/{r}/pulls/{n}` or `/issues/{n}`).
/// Every field is optional: the two endpoints overlap but are not identical,
/// and a missing field must degrade the status line, not fail the lookup.
#[derive(Debug, Default, serde::Deserialize)]
struct ArtifactPayload {
    #[serde(default)]
    title: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    merged_at: Option<String>,
    /// Not part of the REST payload — GraphQL and some enterprise proxies
    /// supply it, so it is read when present and omitted otherwise.
    #[serde(default, alias = "reviewDecision")]
    review_decision: Option<String>,
    /// `completed` / `not_planned` on closed issues.
    #[serde(default)]
    state_reason: Option<String>,
    #[serde(default)]
    assignee: Option<GithubUser>,
    /// Present when an `/issues/{n}` payload is really a pull request.
    #[serde(default)]
    pull_request: Option<serde_json::Value>,
}

#[derive(Debug, serde::Deserialize)]
struct GithubUser {
    #[serde(default)]
    login: String,
}

/// Which kind of artifact a claimed URL pointed at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LinkKind {
    Pull,
    Issue,
}

/// A GitHub artifact named by a URL the author already posted.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LinkTarget {
    owner: String,
    repo: String,
    kind: LinkKind,
    number: u64,
}

/// Normalize a configured host to the `host[:port]` form [`match_url`]
/// compares against: scheme, path, a leading `www.`, and case are dropped so
/// `https://github.com/` and `GitHub.com` are the same host.
fn normalize_host(raw: &str) -> String {
    let host = raw.trim();
    let host = host
        .strip_prefix("https://")
        .or_else(|| host.strip_prefix("http://"))
        .unwrap_or(host);
    let host = host.split('/').next().unwrap_or(host);
    let host = host.strip_prefix("www.").unwrap_or(host);
    host.to_ascii_lowercase()
}

/// The `host[:port]` of a parsed URL, normalized like [`normalize_host`].
/// `Url::port` is `None` for a scheme's default port, so `https://github.com`
/// and `https://github.com:443` compare equal.
fn url_authority(url: &Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

/// GitHub owner/repo segments are `[A-Za-z0-9._-]`. Anything else — an
/// encoded slash, `..` — could steer the API path, so it is rejected rather
/// than sanitized. Segments are not percent-decoded for the same reason.
fn is_path_safe(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Claim a URL if it is a pull request or issue on our host.
///
/// Accepts `https://{host}/{owner}/{repo}/pull/{n}` and `.../issues/{n}`,
/// with any trailing segments (`/files`, `/commits/abc`) and any query or
/// fragment. Everything else — another host, a repo root, a non-numeric
/// number, a malformed string — yields `None`, which the caller treats as
/// "not ours" and ignores silently.
fn match_url(host: &str, raw: &str) -> Option<LinkTarget> {
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if url_authority(&url)? != host {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let [owner, repo, section, number, ..] = segments.as_slice() else {
        return None;
    };
    let kind = match *section {
        "pull" => LinkKind::Pull,
        "issues" => LinkKind::Issue,
        _ => return None,
    };
    if !is_path_safe(owner) || !is_path_safe(repo) {
        return None;
    }
    let number: u64 = number.parse().ok()?;
    if number == 0 {
        return None;
    }
    Some(LinkTarget {
        owner: (*owner).to_string(),
        repo: (*repo).to_string(),
        kind,
        number,
    })
}

/// Human status for a linked artifact: the state, then whatever qualifies it.
///
/// `merged` is terminal — a merged PR is neither "open" nor meaningfully
/// "closed". A review decision beats an assignee: on a PR "who must act" is
/// the reviewer, and assignees are the fallback signal for issues.
fn link_status(payload: &ArtifactPayload) -> String {
    if payload.merged || payload.merged_at.is_some() {
        return "merged".to_string();
    }
    let state = payload.state.to_ascii_lowercase();
    let mut parts = vec![if state.is_empty() {
        "unknown".to_string()
    } else {
        state.clone()
    }];
    if payload.draft {
        parts.push("draft".to_string());
    }
    if state == "closed" {
        if let Some(reason) = payload.state_reason.as_deref().filter(|r| !r.is_empty()) {
            parts.push(reason.replace('_', " ").to_ascii_lowercase());
        }
    }
    match payload.review_decision.as_deref().filter(|d| !d.is_empty()) {
        Some(decision) => parts.push(decision.replace('_', " ").to_ascii_lowercase()),
        None => {
            if let Some(login) = payload
                .assignee
                .as_ref()
                .map(|a| a.login.as_str())
                .filter(|l| !l.is_empty())
            {
                parts.push(format!("@{login}"));
            }
        }
    }
    parts.join(" · ")
}

/// Build the context item for a linked artifact. An `/issues/{n}` payload
/// carrying `pull_request` is really a PR, and is labelled as one.
fn link_item(host: &str, target: &LinkTarget, payload: &ArtifactPayload) -> ContextItem {
    let kind = match target.kind {
        LinkKind::Pull => ArtifactKind::PullRequest,
        LinkKind::Issue if payload.pull_request.is_some() => ArtifactKind::PullRequest,
        LinkKind::Issue => ArtifactKind::Issue,
    };
    let title = if payload.title.is_empty() {
        format!("{}/{} #{}", target.owner, target.repo, target.number)
    } else {
        payload.title.clone()
    };
    let path = match target.kind {
        LinkKind::Pull => "pull",
        LinkKind::Issue => "issues",
    };
    let url = if payload.html_url.is_empty() {
        format!(
            "https://{host}/{}/{}/{path}/{}",
            target.owner, target.repo, target.number
        )
    } else {
        payload.html_url.clone()
    };
    ContextItem {
        source: "github".to_string(),
        kind,
        title,
        url,
        status: link_status(payload),
        snippet: String::new(),
        confidence: LINK_CONFIDENCE,
    }
}

/// Best-first, one item per artifact. The same PR reached from a link and
/// from prose is one context line, kept at the higher confidence.
fn dedupe_by_url(mut items: Vec<ContextItem>) -> Vec<ContextItem> {
    items.sort_by(|a, b| b.confidence.total_cmp(&a.confidence));
    let mut seen: HashSet<String> = HashSet::new();
    items.retain(|item| seen.insert(item.url.clone()));
    items
}

/// Which extracted refs the *prose* path answers: pull requests always,
/// issues only when they lack a Jira-style key — `ABC-123` belongs to Jira.
/// Link refs are excluded here; [`GithubConnector::resolve_links`] owns them.
fn handles_ref(r: &ExtractedRef) -> bool {
    if r.is_link() {
        return false;
    }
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

    /// A `/repos/{o}/{r}/pulls/{n}` response, trimmed to the fields we read.
    const PR_FIXTURE: &str = r#"{
        "number": 482,
        "title": "Add retry logic to the payments worker",
        "html_url": "https://github.com/ever-co/ever-gauzy/pull/482",
        "state": "open",
        "draft": true,
        "merged": false,
        "merged_at": null,
        "assignee": { "login": "evereq" }
    }"#;

    /// A `/repos/{o}/{r}/issues/{n}` response for an assigned open issue.
    const ISSUE_FIXTURE: &str = r#"{
        "number": 91,
        "title": "Digest scheduler drifts by an hour",
        "html_url": "https://github.com/ever-co/ever-async/issues/91",
        "state": "open",
        "assignee": { "login": "octocat" }
    }"#;

    fn fixture_hits() -> Vec<SearchHit> {
        serde_json::from_str::<SearchResponse>(FIXTURE)
            .unwrap()
            .items
    }

    fn payload(raw: &str) -> ArtifactPayload {
        serde_json::from_str(raw).unwrap()
    }

    fn vague_pr_ref() -> ExtractedRef {
        ExtractedRef::phrase(ArtifactKind::PullRequest, "the PR", None)
    }

    fn pr_target() -> LinkTarget {
        LinkTarget {
            owner: "ever-co".into(),
            repo: "ever-gauzy".into(),
            kind: LinkKind::Pull,
            number: 482,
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
        let refs = vec![ExtractedRef::phrase(
            ArtifactKind::PullRequest,
            "PR #471",
            Some("471".into()),
        )];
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

        assert!(!handles_ref(&ExtractedRef::phrase(
            ArtifactKind::Issue,
            "EVER-123",
            Some("EVER-123".into())
        )));
        assert!(handles_ref(&ExtractedRef::phrase(
            ArtifactKind::Issue,
            "issue 482",
            Some("482".into())
        )));
        assert!(handles_ref(&vague_pr_ref()));
        assert!(!handles_ref(&ExtractedRef::phrase(
            ArtifactKind::Task,
            "my task",
            None
        )));
        // Link refs belong to the link path, never to the search path.
        assert!(!handles_ref(&ExtractedRef::link(
            "https://github.com/ever-co/ever-async/pull/7"
        )));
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
        assert_eq!(connector.host, DEFAULT_HOST);
        assert_eq!(connector.org.as_deref(), Some("ever-co"));
        assert_eq!(
            connector.user_map.get("U123").map(String::as_str),
            Some("evereq")
        );
    }

    #[test]
    fn enterprise_host_is_configurable_and_normalized() {
        std::env::set_var("EVER_ASYNC_GH_TEST_TOKEN_3", "not-a-real-token");
        let section: PluginSection = toml::from_str(
            "token_env = \"EVER_ASYNC_GH_TEST_TOKEN_3\"\nhost = \"https://GitHub.Corp.Example/\"\napi_base = \"https://github.corp.example/api/v3/\"\n",
        )
        .unwrap();
        let connector = GithubConnector::from_config(&section).unwrap();
        assert_eq!(connector.host, "github.corp.example");
        assert_eq!(connector.api_base, "https://github.corp.example/api/v3");
        assert_eq!(
            match_url(
                &connector.host,
                "https://github.corp.example/acme/app/pull/3"
            ),
            Some(LinkTarget {
                owner: "acme".into(),
                repo: "app".into(),
                kind: LinkKind::Pull,
                number: 3,
            })
        );
        // The public host is NOT ours once `host` is overridden.
        assert!(match_url(&connector.host, "https://github.com/acme/app/pull/3").is_none());
    }

    #[test]
    fn link_matcher_accepts_pull_and_issue_urls() {
        assert_eq!(
            match_url(
                DEFAULT_HOST,
                "https://github.com/ever-co/ever-gauzy/pull/482"
            ),
            Some(pr_target())
        );
        assert_eq!(
            match_url(
                DEFAULT_HOST,
                "https://github.com/ever-co/ever-async/issues/91"
            ),
            Some(LinkTarget {
                owner: "ever-co".into(),
                repo: "ever-async".into(),
                kind: LinkKind::Issue,
                number: 91,
            })
        );
        // Trailing segments, query, fragment, `www.` and a default port all
        // still name the same artifact.
        for raw in [
            "https://github.com/ever-co/ever-gauzy/pull/482/files",
            "https://github.com/ever-co/ever-gauzy/pull/482#discussion_r1",
            "https://github.com/ever-co/ever-gauzy/pull/482?diff=split",
            "https://www.github.com/ever-co/ever-gauzy/pull/482/",
            "https://github.com:443/ever-co/ever-gauzy/pull/482",
            "http://github.com/ever-co/ever-gauzy/pull/482",
        ] {
            assert_eq!(match_url(DEFAULT_HOST, raw), Some(pr_target()), "{raw}");
        }
    }

    #[test]
    fn link_matcher_rejects_foreign_hosts_and_other_paths() {
        for raw in [
            "https://gitlab.com/ever-co/ever-gauzy/pull/482",
            "https://github.com.evil.example/ever-co/ever-gauzy/pull/482",
            "https://github.com/ever-co/ever-gauzy",
            "https://github.com/ever-co/ever-gauzy/pulls",
            "https://github.com/ever-co/ever-gauzy/pull/not-a-number",
            "https://github.com/ever-co/ever-gauzy/pull/0",
            "https://github.com/ever-co/ever-gauzy/commit/abc123",
            "https://github.com/orgs/ever-co/projects/4",
            "https://yourorg.atlassian.net/browse/EVER-123",
            "ftp://github.com/ever-co/ever-gauzy/pull/482",
        ] {
            assert!(match_url(DEFAULT_HOST, raw).is_none(), "{raw}");
        }
    }

    #[test]
    fn link_matcher_never_panics_on_malformed_input() {
        for raw in [
            "",
            "   ",
            "not a url",
            "https://",
            "http:///pull/1",
            "https://github.com/%2e%2e/%2e%2e/pull/1",
            "https://github.com/../../pull/1",
            "javascript:alert(1)",
            "https://github.com/ever-co/ever-gauzy/pull/99999999999999999999999",
        ] {
            assert!(match_url(DEFAULT_HOST, raw).is_none(), "{raw}");
        }
    }

    #[test]
    fn linked_pr_maps_to_a_context_item_at_full_confidence() {
        let item = link_item(DEFAULT_HOST, &pr_target(), &payload(PR_FIXTURE));
        assert_eq!(item.source, "github");
        assert_eq!(item.kind, ArtifactKind::PullRequest);
        assert_eq!(item.title, "Add retry logic to the payments worker");
        assert_eq!(item.url, "https://github.com/ever-co/ever-gauzy/pull/482");
        assert_eq!(item.status, "open · draft · @evereq");
        assert!((item.confidence - 0.99).abs() < f32::EPSILON);
    }

    #[test]
    fn status_reflects_merge_review_and_closure() {
        let merged = ArtifactPayload {
            state: "closed".into(),
            merged: true,
            ..Default::default()
        };
        assert_eq!(link_status(&merged), "merged");

        let merged_at_only = ArtifactPayload {
            state: "closed".into(),
            merged_at: Some("2026-08-06T10:00:00Z".into()),
            ..Default::default()
        };
        assert_eq!(link_status(&merged_at_only), "merged");

        let in_review = ArtifactPayload {
            state: "open".into(),
            review_decision: Some("CHANGES_REQUESTED".into()),
            assignee: Some(GithubUser {
                login: "evereq".into(),
            }),
            ..Default::default()
        };
        // A review decision answers "who must act" better than an assignee.
        assert_eq!(link_status(&in_review), "open · changes requested");

        let dropped = ArtifactPayload {
            state: "closed".into(),
            state_reason: Some("not_planned".into()),
            ..Default::default()
        };
        assert_eq!(link_status(&dropped), "closed · not planned");

        assert_eq!(link_status(&ArtifactPayload::default()), "unknown");
    }

    #[test]
    fn linked_issue_keeps_its_kind_and_owner() {
        let target = LinkTarget {
            owner: "ever-co".into(),
            repo: "ever-async".into(),
            kind: LinkKind::Issue,
            number: 91,
        };
        let item = link_item(DEFAULT_HOST, &target, &payload(ISSUE_FIXTURE));
        assert_eq!(item.kind, ArtifactKind::Issue);
        assert_eq!(item.status, "open · @octocat");
        assert_eq!(item.url, "https://github.com/ever-co/ever-async/issues/91");
    }

    #[test]
    fn issue_url_pointing_at_a_pull_request_is_labelled_a_pull_request() {
        let target = LinkTarget {
            owner: "ever-co".into(),
            repo: "ever-async".into(),
            kind: LinkKind::Issue,
            number: 7,
        };
        let payload = payload(
            r#"{
                "title": "Unfurl links with status",
                "html_url": "https://github.com/ever-co/ever-async/pull/7",
                "state": "open",
                "pull_request": { "url": "https://api.github.com/repos/ever-co/ever-async/pulls/7" }
            }"#,
        );
        let item = link_item(DEFAULT_HOST, &target, &payload);
        assert_eq!(item.kind, ArtifactKind::PullRequest);
    }

    #[test]
    fn a_payload_without_urls_falls_back_to_the_canonical_link() {
        let item = link_item(DEFAULT_HOST, &pr_target(), &ArtifactPayload::default());
        assert_eq!(item.url, "https://github.com/ever-co/ever-gauzy/pull/482");
        assert_eq!(item.title, "ever-co/ever-gauzy #482");
    }

    #[test]
    fn dedupe_keeps_one_item_per_url_at_the_higher_confidence() {
        let url = "https://github.com/ever-co/ever-gauzy/pull/482";
        let make = |confidence: f32| ContextItem {
            source: "github".into(),
            kind: ArtifactKind::PullRequest,
            title: "Add retry logic to the payments worker".into(),
            url: url.into(),
            status: "open".into(),
            snippet: String::new(),
            confidence,
        };
        let items = dedupe_by_url(vec![make(KEYED_CONFIDENCE), make(LINK_CONFIDENCE)]);
        assert_eq!(items.len(), 1);
        assert!((items[0].confidence - LINK_CONFIDENCE).abs() < f32::EPSILON);
    }

    fn query_with(refs: Vec<ExtractedRef>) -> ResolveQuery {
        ResolveQuery {
            connection_id: None,
            tenant: "default".into(),
            channel: "slack".into(),
            workspace: "T1".into(),
            author: UserRef {
                id: "U999".into(),
                display_name: String::new(),
                is_bot: false,
            },
            text: "the PR is ready".into(),
            refs,
            conversation: "C1".into(),
        }
    }

    fn test_connector(env_key: &str) -> GithubConnector {
        std::env::set_var(env_key, "not-a-real-token");
        let section: PluginSection =
            toml::from_str(&format!("token_env = \"{env_key}\"\n")).unwrap();
        GithubConnector::from_config(&section).unwrap()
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
        let connector = test_connector("EVER_ASYNC_GH_TEST_TOKEN_2");
        // Unmapped author short-circuits before any network call.
        let items = poll_ready(connector.resolve(&query_with(vec![vague_pr_ref()]))).unwrap();
        assert!(items.is_empty());
    }

    #[test]
    fn links_on_other_hosts_resolve_to_nothing_without_a_request() {
        let connector = test_connector("EVER_ASYNC_GH_TEST_TOKEN_4");
        let query = query_with(vec![
            ExtractedRef::link("https://yourorg.atlassian.net/browse/EVER-123"),
            ExtractedRef::link("https://app.gauzy.co/#/pages/tasks/dashboard"),
            ExtractedRef::link("nonsense"),
        ]);
        // No GitHub URL and no prose ref: completes without touching the API.
        let items = poll_ready(connector.resolve(&query)).unwrap();
        assert!(items.is_empty());
    }
}
