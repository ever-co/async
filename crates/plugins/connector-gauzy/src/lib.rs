//! Ever Gauzy connector — resolves "my last task" style references, and the
//! Gauzy links a message already carries, into links + status from the
//! author's Gauzy workspace.
//!
//! MVP per `docs/integrations/gauzy.md`: auth is a hand-issued personal API
//! token (`Authorization: Bearer …` + `Tenant-Id` header) and the chat-user →
//! employee mapping is a static `[connectors.gauzy.user_map]` table. The
//! Gauzy-side `integration-ever-async` plugin will replace both with
//! integration-scoped credentials and a managed mapping. Like every plugin,
//! this crate depends only on `ever-async-core`.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use ever_async_core::{
    async_trait, section_secret, section_str, ArtifactKind, AsyncError, ConnectorPlugin,
    ContextItem, ExtractedRef, PluginInfo, PluginKind, PluginSection, ResolveQuery, Result,
};
use serde::Deserialize;
use url::Url;

/// Gauzy cloud API endpoint used when the section has no `base_url`.
const DEFAULT_API_BASE: &str = "https://api.gauzy.co";
/// Gauzy cloud web app used when the section has no `app_base_url`.
const DEFAULT_APP_BASE: &str = "https://app.gauzy.co";
/// Hard ceiling on confidence: user_map and the task filter are hand-mapped
/// approximations until the Gauzy-side integration exists, so this connector
/// can never be certain it found what the author meant.
const CONFIDENCE_CAP: f32 = 0.8;
/// Confidence for a task named by a URL the author posted. Higher than any
/// inferred match — the id is exact — but below the 0.99 the GitHub and Jira
/// connectors use, because the Gauzy deep-link shape is still being finalized
/// and the route we matched may not stay the canonical one.
const LINK_CONFIDENCE: f32 = 0.95;
/// Recency score of the most recently active task; each older task loses
/// [`RECENCY_STEP`], never dropping below [`RECENCY_FLOOR`].
const RECENCY_BASE: f32 = 0.5;
const RECENCY_STEP: f32 = 0.05;
const RECENCY_FLOOR: f32 = 0.1;
/// Weight of title-token overlap with the message text (0..=this).
const OVERLAP_WEIGHT: f32 = 0.4;
/// How many tasks to pull per resolve — the author's short recent tail.
const PAGE_SIZE: &str = "10";
/// Longest id accepted from a URL, so a crafted link cannot grow the API path.
const MAX_TASK_ID_LEN: usize = 64;

/// [`ConnectorPlugin`] backed by the Ever Gauzy REST API.
///
/// Configured from a `[connectors.gauzy]` section:
///
/// ```toml
/// [connectors.gauzy]
/// base_url = "https://api.gauzy.co"       # optional, this is the default
/// token_env = "GAUZY_API_TOKEN"           # secret lives in the environment
/// tenant_id = "..."                       # Gauzy tenant
/// organization_id = "..."                 # Gauzy organization
/// app_base_url = "https://app.gauzy.co"   # optional, this is the default
///
/// [connectors.gauzy.user_map]             # chat user id -> employee id
/// U0123ABC = "gauzy-employee-uuid"
/// ```
///
/// `app_base_url` doubles as the link matcher's host: only URLs on that host
/// are claimed, everything else is left to the other connectors.
pub struct GauzyConnector {
    client: reqwest::Client,
    base_url: String,
    token: String,
    tenant_id: String,
    organization_id: String,
    app_base_url: String,
    /// `host[:port]` of `app_base_url`, used to claim links.
    link_host: String,
    user_map: HashMap<String, String>,
}

// Manual impl: never expose `token`, even in debug output.
impl std::fmt::Debug for GauzyConnector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GauzyConnector")
            .field("base_url", &self.base_url)
            .field("tenant_id", &self.tenant_id)
            .field("organization_id", &self.organization_id)
            .field("app_base_url", &self.app_base_url)
            .field("link_host", &self.link_host)
            .field("user_map_len", &self.user_map.len())
            .field("token", &"<redacted>")
            .finish()
    }
}

/// One task as Gauzy returns it; anything beyond `id`/`title` is optional
/// because the payload shape varies across Gauzy versions.
#[derive(Debug, Clone, Deserialize)]
struct GauzyTask {
    id: String,
    title: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(rename = "taskNumber", default)]
    task_number: Option<String>,
}

impl GauzyTask {
    /// Statuses that clearly mean "no longer the author's active work".
    /// Unknown or missing statuses count as open — better a stale candidate
    /// than a silently dropped one.
    fn is_open(&self) -> bool {
        match &self.status {
            None => true,
            Some(s) => !matches!(
                s.to_lowercase().as_str(),
                "completed" | "done" | "closed" | "cancelled" | "canceled"
            ),
        }
    }

    /// Display title, prefixed with the human task number when Gauzy sends one.
    fn display_title(&self) -> String {
        match self.task_number.as_deref() {
            Some(number) if !number.is_empty() => format!("{number} {}", self.title),
            _ => self.title.clone(),
        }
    }
}

impl GauzyConnector {
    /// Build a connector from its plugin section. Fails with
    /// [`AsyncError::Config`] when the token secret cannot be resolved or a
    /// required id is missing.
    pub fn from_config(section: &PluginSection) -> Result<Self> {
        let token = section_secret(section, "token")?;
        let base_url = section_str(section, "base_url")
            .unwrap_or_else(|| DEFAULT_API_BASE.to_string())
            .trim_end_matches('/')
            .to_string();
        let tenant_id = section_str(section, "tenant_id")
            .ok_or_else(|| AsyncError::Config("connectors.gauzy: missing `tenant_id`".into()))?;
        let organization_id = section_str(section, "organization_id").ok_or_else(|| {
            AsyncError::Config("connectors.gauzy: missing `organization_id`".into())
        })?;
        let app_base_url = section_str(section, "app_base_url")
            .unwrap_or_else(|| DEFAULT_APP_BASE.to_string())
            .trim_end_matches('/')
            .to_string();
        // An unparseable app_base_url breaks every link we would emit, not
        // just the ones we claim.
        let link_host = Url::parse(&app_base_url)
            .ok()
            .as_ref()
            .and_then(url_authority)
            .ok_or_else(|| {
                AsyncError::Config(
                    "connectors.gauzy: `app_base_url` is not a URL with a host".into(),
                )
            })?;
        let user_map = parse_user_map(section)?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| AsyncError::Config(format!("gauzy: http client: {e}")))?;
        Ok(Self {
            client,
            base_url,
            token,
            tenant_id,
            organization_id,
            app_base_url,
            link_host,
            user_map,
        })
    }

    /// Fetch the employee's recent tasks from Gauzy.
    ///
    /// The endpoint + filter shape live in this ONE function on purpose: the
    /// exact pagination/filter params (`where[members][id]`, status filter,
    /// ordering) must be tuned against the live Gauzy API, and the Gauzy-side
    /// `integration-ever-async` plugin will replace this hand-built query
    /// with integration-scoped endpoints. Fix it here and nothing else moves.
    async fn fetch_tasks(&self, employee_id: &str) -> Result<Vec<GauzyTask>> {
        let url = format!("{}/api/tasks/pagination", self.base_url);
        let response = self
            .client
            .get(&url)
            .bearer_auth(&self.token)
            .header("Tenant-Id", &self.tenant_id)
            .query(&[
                ("take", PAGE_SIZE),
                ("where[organizationId]", self.organization_id.as_str()),
                ("where[members][id]", employee_id),
            ])
            .send()
            .await
            .map_err(|e| AsyncError::Http(format!("gauzy: task fetch failed: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            return Err(AsyncError::Connector(format!(
                "gauzy: task fetch returned {status}"
            )));
        }
        let body = response
            .text()
            .await
            .map_err(|e| AsyncError::Http(format!("gauzy: reading task response: {e}")))?;
        parse_tasks(&body)
    }

    /// Fetch the one task a link names.
    ///
    /// Never returns an error: the pipeline discards a connector's whole
    /// result on `Err`, so a task we cannot read (deleted, another tenant →
    /// 403/404) must cost the message nothing but this one item.
    async fn fetch_task(&self, task_id: &str) -> Option<GauzyTask> {
        let url = format!("{}/api/tasks/{task_id}", self.base_url);
        let response = match self
            .client
            .get(&url)
            .bearer_auth(&self.token)
            .header("Tenant-Id", &self.tenant_id)
            .send()
            .await
        {
            Ok(response) => response,
            Err(e) => {
                tracing::debug!(error = %e, "gauzy: link lookup failed, skipping");
                return None;
            }
        };
        let status = response.status();
        if !status.is_success() {
            tracing::debug!(%status, task_id, "gauzy: linked task not readable, skipping");
            return None;
        }
        let body = match response.text().await {
            Ok(body) => body,
            Err(e) => {
                tracing::debug!(error = %e, "gauzy: reading linked task failed, skipping");
                return None;
            }
        };
        match serde_json::from_str::<GauzyTask>(&body) {
            Ok(task) => Some(task),
            Err(e) => {
                tracing::debug!(error = %e, task_id, "gauzy: linked task payload unusable");
                None
            }
        }
    }

    /// Enrich every Gauzy link in the query. Returns the items plus the task
    /// ids they resolved, so the inference pass does not repeat them.
    async fn resolve_links(&self, query: &ResolveQuery) -> (Vec<ContextItem>, HashSet<String>) {
        let mut items = Vec::new();
        let mut resolved: HashSet<String> = HashSet::new();
        let mut attempted: HashSet<String> = HashSet::new();
        for raw in query.refs.iter().filter_map(|r| r.url.as_deref()) {
            // A URL on someone else's host is not ours: no item, no error.
            let Some(task_id) = match_url(&self.link_host, raw) else {
                continue;
            };
            if !attempted.insert(task_id.clone()) {
                continue;
            }
            if let Some(task) = self.fetch_task(&task_id).await {
                // A linked task is shown whatever its status: "completed" is
                // exactly the answer the reader of the link needs.
                resolved.insert(task.id.clone());
                items.push(ContextItem {
                    source: "gauzy".to_string(),
                    kind: ArtifactKind::Task,
                    title: task.display_title(),
                    // The URL as posted: it is known to work, and the
                    // canonical deep-link route is not settled yet.
                    url: raw.to_string(),
                    status: task.status.clone().unwrap_or_default(),
                    snippet: String::new(),
                    confidence: LINK_CONFIDENCE,
                });
            }
        }
        (items, resolved)
    }

    /// Turn fetched tasks into scored [`ContextItem`]s, best-first. Closed
    /// tasks are dropped, as are tasks already answered from a link; the
    /// input order is assumed most-recent-first.
    fn to_context_items(
        &self,
        tasks: &[GauzyTask],
        query_text: &str,
        already_linked: &HashSet<String>,
    ) -> Vec<ContextItem> {
        // Deep-linking to a single task needs the Gauzy-side integration
        // (routes vary by workspace layout); until then every item points at
        // the tasks dashboard.
        let url = format!("{}/#/pages/tasks/dashboard", self.app_base_url);
        let mut items: Vec<ContextItem> = tasks
            .iter()
            .filter(|t| t.is_open() && !already_linked.contains(&t.id))
            .enumerate()
            .map(|(recency_index, task)| ContextItem {
                source: "gauzy".to_string(),
                kind: ArtifactKind::Task,
                title: task.display_title(),
                url: url.clone(),
                status: task.status.clone().unwrap_or_default(),
                snippet: String::new(),
                confidence: score(recency_index, &task.title, query_text),
            })
            .collect();
        // Stable sort: equal scores keep recency order.
        items.sort_by(|a, b| b.confidence.total_cmp(&a.confidence));
        items
    }
}

/// Parse the `user_map` sub-table (chat user id → Gauzy employee id).
fn parse_user_map(section: &PluginSection) -> Result<HashMap<String, String>> {
    let mut map = HashMap::new();
    let Some(value) = section.get("user_map") else {
        return Ok(map);
    };
    let table = value
        .as_table()
        .ok_or_else(|| AsyncError::Config("connectors.gauzy: `user_map` must be a table".into()))?;
    for (chat_id, employee) in table {
        let employee_id = employee.as_str().ok_or_else(|| {
            AsyncError::Config(format!(
                "connectors.gauzy: user_map entry `{chat_id}` must be a string employee id"
            ))
        })?;
        map.insert(chat_id.clone(), employee_id.to_string());
    }
    Ok(map)
}

/// Parse a Gauzy task listing: either `{"items": [...]}` (the pagination
/// endpoint) or a bare `[...]`. Items missing `id`/`title` (or otherwise
/// malformed) are skipped rather than failing the batch.
fn parse_tasks(body: &str) -> Result<Vec<GauzyTask>> {
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| AsyncError::Connector(format!("gauzy: invalid task JSON: {e}")))?;
    let items = match value {
        serde_json::Value::Array(items) => items,
        serde_json::Value::Object(mut map) => match map.remove("items") {
            Some(serde_json::Value::Array(items)) => items,
            _ => {
                return Err(AsyncError::Connector(
                    "gauzy: task payload has no `items` array".into(),
                ))
            }
        },
        _ => {
            return Err(AsyncError::Connector(
                "gauzy: unexpected task payload shape".into(),
            ))
        }
    };
    Ok(items
        .into_iter()
        .filter_map(|item| serde_json::from_value(item).ok())
        .collect())
}

/// The `host[:port]` of a URL, lower-cased with a leading `www.` dropped.
/// `Url::port` is `None` for a scheme's default port, so `https://app.gauzy.co`
/// and `https://app.gauzy.co:443` compare equal.
fn url_authority(url: &Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

/// Claim a URL if it names a task in our Gauzy workspace, returning the id.
///
/// The Gauzy deep-link shape is not final, so this matches conservatively and
/// says exactly what it accepts — only on `host`, and only these forms:
///
/// 1. **Hash route** (what the app writes today): `…/#/pages/tasks/…`. The
///    fragment is treated as a path (plus an optional `?query`).
/// 2. **Plain path**: `…/pages/tasks/…`, for when the app drops hash routing.
/// 3. In either form, an explicit `taskId` / `task_id` / `task` query
///    parameter wins, since it names the task unambiguously.
/// 4. Otherwise, the **last UUID-shaped segment** after `pages/tasks` is the
///    task id. View segments (`dashboard`, `team`, `me`) are not UUIDs, so a
///    plain `…/#/pages/tasks/dashboard` link yields `None` rather than a guess.
///
/// Values are not percent-decoded and must stay `[A-Za-z0-9._-]`: a decoded
/// `/` would let a crafted link steer the API path.
fn match_url(host: &str, raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if url_authority(&url)? != host {
        return None;
    }

    if let Some(fragment) = url.fragment() {
        let (path, query) = match fragment.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (fragment, None),
        };
        let found = query
            .and_then(task_id_param)
            .or_else(|| task_id_in_route(path));
        if found.is_some() {
            return found;
        }
    }

    url.query()
        .and_then(task_id_param)
        .or_else(|| task_id_in_route(url.path()))
}

/// Read a task id out of a raw `k=v&k=v` query string.
fn task_id_param(query: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (matches!(name, "taskId" | "task_id" | "task") && is_task_id(value))
            .then(|| value.to_string())
    })
}

/// Read the task id out of a `…/pages/tasks/<view>/<uuid>` route.
fn task_id_in_route(path: &str) -> Option<String> {
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let anchor = segments
        .windows(2)
        .position(|w| w[0] == "pages" && w[1] == "tasks")?;
    segments[anchor + 2..]
        .iter()
        .rev()
        .find(|segment| is_uuid(segment))
        .map(|segment| (*segment).to_string())
}

/// Accepted shape for an id taken from a URL: URL-safe, bounded, non-empty.
fn is_task_id(candidate: &str) -> bool {
    !candidate.is_empty()
        && candidate.len() <= MAX_TASK_ID_LEN
        && candidate
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// `8-4-4-4-12` hex — the shape of every Gauzy entity id.
fn is_uuid(candidate: &str) -> bool {
    const GROUPS: [usize; 5] = [8, 4, 4, 4, 12];
    let mut parts = candidate.split('-');
    for len in GROUPS {
        match parts.next() {
            Some(part) if part.len() == len && part.bytes().all(|b| b.is_ascii_hexdigit()) => {}
            _ => return false,
        }
    }
    parts.next().is_none()
}

/// Best-first, one item per URL: the same task reached twice is one line.
fn dedupe_by_url(mut items: Vec<ContextItem>) -> Vec<ContextItem> {
    items.sort_by(|a, b| b.confidence.total_cmp(&a.confidence));
    let mut seen: HashSet<String> = HashSet::new();
    items.retain(|item| seen.insert(item.url.clone()));
    items
}

/// True when the query carries a reference the *inference* path should
/// answer: task refs, and issue refs *without* a Jira-style key (`ABC-123`
/// keys belong to the Jira connector). Link refs are excluded — they are
/// exact, and [`GauzyConnector::resolve_links`] owns them.
fn wants_tasks(refs: &[ExtractedRef]) -> bool {
    refs.iter().any(|r| {
        !r.is_link()
            && match r.kind {
                ArtifactKind::Task => true,
                ArtifactKind::Issue => r.key.as_deref().is_none_or(|k| !is_jira_style_key(k)),
                _ => false,
            }
    })
}

/// `ABC-123` — uppercase project key, dash, numeric suffix.
fn is_jira_style_key(key: &str) -> bool {
    let Some((prefix, digits)) = key.split_once('-') else {
        return false;
    };
    prefix
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_uppercase())
        && prefix
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        && !digits.is_empty()
        && digits.chars().all(|c| c.is_ascii_digit())
}

/// Confidence = recency (position in the most-recent-first task list) plus
/// title-token overlap with the message, capped at [`CONFIDENCE_CAP`].
fn score(recency_index: usize, title: &str, query_text: &str) -> f32 {
    let recency = (RECENCY_BASE - RECENCY_STEP * recency_index as f32).max(RECENCY_FLOOR);
    (recency + OVERLAP_WEIGHT * title_overlap(title, query_text)).min(CONFIDENCE_CAP)
}

/// Fraction of the title's tokens that also appear in the message (0..=1).
fn title_overlap(title: &str, query_text: &str) -> f32 {
    let title_tokens = tokens(title);
    if title_tokens.is_empty() {
        return 0.0;
    }
    let query_tokens: HashSet<String> = tokens(query_text).into_iter().collect();
    let hits = title_tokens
        .iter()
        .filter(|t| query_tokens.contains(*t))
        .count();
    hits as f32 / title_tokens.len() as f32
}

/// Lowercased alphanumeric tokens of 3+ chars — short glue words carry no
/// matching signal.
fn tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.chars().count() >= 3)
        .map(|t| t.to_lowercase())
        .collect()
}

#[async_trait]
impl ConnectorPlugin for GauzyConnector {
    fn info(&self) -> PluginInfo {
        PluginInfo::new(
            "gauzy",
            "Ever Gauzy",
            env!("CARGO_PKG_VERSION"),
            PluginKind::Connector,
        )
    }

    async fn resolve(&self, query: &ResolveQuery) -> Result<Vec<ContextItem>> {
        // Links first: they are exact, need no user_map, and the ids they
        // resolve keep the inference pass from repeating the same task.
        let (mut items, linked) = self.resolve_links(query).await;

        if wants_tasks(&query.refs) {
            // No mapping means "not our user" — a normal empty answer, not an
            // error (the mapping table is hand-maintained in the MVP).
            match self.user_map.get(&query.author.id) {
                Some(employee_id) => {
                    let tasks = self.fetch_tasks(employee_id).await?;
                    let inferred = self.to_context_items(&tasks, &query.text, &linked);
                    tracing::debug!(
                        fetched = tasks.len(),
                        resolved = inferred.len(),
                        "gauzy: resolved task context"
                    );
                    items.extend(inferred);
                }
                None => {
                    tracing::debug!(author = %query.author.id, "gauzy: author has no employee mapping")
                }
            }
        }

        Ok(dedupe_by_url(items))
    }

    async fn health(&self) -> Result<()> {
        let url = format!("{}/api/tasks/pagination", self.base_url);
        let response = self
            .client
            .get(&url)
            .bearer_auth(&self.token)
            .header("Tenant-Id", &self.tenant_id)
            .query(&[("take", "1")])
            .send()
            .await
            .map_err(|e| AsyncError::Http(format!("gauzy: health check failed: {e}")))?;
        let status = response.status();
        if status.is_success() {
            Ok(())
        } else {
            Err(AsyncError::Connector(format!(
                "gauzy: health check returned {status}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::{toml, UserRef};

    const ITEMS_FIXTURE: &str = r#"{
        "items": [
            {"id": "t1", "title": "Fix login redirect", "status": "in-progress", "taskNumber": "EVR-42"},
            {"id": "t2", "title": "Write onboarding docs", "status": "open"},
            {"id": "malformed-no-title"},
            {"id": "t3", "title": "Ship release notes", "status": "completed"}
        ]
    }"#;

    const BARE_FIXTURE: &str = r#"[
        {"id": "t1", "title": "Fix login redirect"},
        {"id": "t2", "title": "Write onboarding docs", "taskNumber": "EVR-7"}
    ]"#;

    /// A `GET /api/tasks/{id}` response, trimmed to the fields we read.
    const TASK_FIXTURE: &str = r#"{
        "id": "0b3f6a1c-7d21-4f8e-9a55-2c1e4b7d9f30",
        "title": "Fix login redirect",
        "status": "in-progress",
        "taskNumber": "EVR-42"
    }"#;

    const TASK_UUID: &str = "0b3f6a1c-7d21-4f8e-9a55-2c1e4b7d9f30";
    const APP_HOST: &str = "app.gauzy.co";

    fn section() -> PluginSection {
        // Unique env var name: tests in this binary run in parallel.
        std::env::set_var("GAUZY_TEST_TOKEN_9C2E", "sekret");
        toml::from_str(
            r#"
            token_env = "GAUZY_TEST_TOKEN_9C2E"
            tenant_id = "tenant-1"
            organization_id = "org-1"

            [user_map]
            U0123ABC = "emp-1"
            "#,
        )
        .unwrap()
    }

    fn task_query(author_id: &str, text: &str) -> ResolveQuery {
        ResolveQuery {
            author: UserRef {
                id: author_id.to_string(),
                display_name: String::new(),
                is_bot: false,
            },
            text: text.to_string(),
            refs: vec![ExtractedRef::phrase(
                ArtifactKind::Task,
                "my last task",
                None,
            )],
            conversation: "C1".to_string(),
        }
    }

    #[test]
    fn parses_items_shape_and_skips_malformed_entries() {
        let tasks = parse_tasks(ITEMS_FIXTURE).unwrap();
        assert_eq!(tasks.len(), 3);
        assert_eq!(tasks[0].task_number.as_deref(), Some("EVR-42"));
        assert_eq!(tasks[1].status.as_deref(), Some("open"));
    }

    #[test]
    fn parses_bare_array_shape() {
        let tasks = parse_tasks(BARE_FIXTURE).unwrap();
        assert_eq!(tasks.len(), 2);
        assert!(tasks[0].status.is_none());
        assert_eq!(tasks[1].task_number.as_deref(), Some("EVR-7"));
    }

    #[test]
    fn rejects_unexpected_payload_shapes() {
        assert!(parse_tasks("not json").is_err());
        assert!(parse_tasks("42").is_err());
        assert!(parse_tasks(r#"{"total": 3}"#).is_err());
    }

    #[test]
    fn from_config_applies_defaults() {
        let connector = GauzyConnector::from_config(&section()).unwrap();
        assert_eq!(connector.base_url, DEFAULT_API_BASE);
        assert_eq!(connector.app_base_url, DEFAULT_APP_BASE);
        assert_eq!(connector.link_host, APP_HOST);
        assert_eq!(
            connector.user_map.get("U0123ABC").map(String::as_str),
            Some("emp-1")
        );
    }

    #[test]
    fn from_config_missing_ids_is_a_config_error() {
        std::env::set_var("GAUZY_TEST_TOKEN_9C2E", "sekret");
        let section: PluginSection =
            toml::from_str(r#"token_env = "GAUZY_TEST_TOKEN_9C2E""#).unwrap();
        let err = GauzyConnector::from_config(&section).unwrap_err();
        assert!(matches!(err, AsyncError::Config(_)));
    }

    #[test]
    fn from_config_unparseable_app_base_url_is_a_config_error() {
        std::env::set_var("GAUZY_TEST_TOKEN_9C2E", "sekret");
        let section: PluginSection = toml::from_str(
            r#"
            token_env = "GAUZY_TEST_TOKEN_9C2E"
            tenant_id = "tenant-1"
            organization_id = "org-1"
            app_base_url = "not a url"
            "#,
        )
        .unwrap();
        assert!(matches!(
            GauzyConnector::from_config(&section),
            Err(AsyncError::Config(_))
        ));
    }

    #[test]
    fn scoring_rewards_overlap_and_recency_and_respects_the_cap() {
        let text = "I pushed a fix for the login redirect just now";
        // Same position: the overlapping title wins.
        assert!(score(0, "Fix login redirect", text) > score(0, "Write onboarding docs", text));
        // Same title: the more recent task wins.
        assert!(score(0, "Fix login redirect", text) > score(4, "Fix login redirect", text));
        // Full overlap on the freshest task still cannot exceed the cap.
        assert_eq!(
            score(0, "fix login redirect", "fix login redirect"),
            CONFIDENCE_CAP
        );
    }

    #[test]
    fn context_items_are_filtered_prefixed_and_best_first() {
        let connector = GauzyConnector::from_config(&section()).unwrap();
        let tasks = parse_tasks(ITEMS_FIXTURE).unwrap();
        let items = connector.to_context_items(
            &tasks,
            "pushed a fix for the login redirect flow",
            &HashSet::new(),
        );
        // The completed task is dropped; two open ones remain.
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "EVR-42 Fix login redirect");
        assert_eq!(items[0].status, "in-progress");
        assert_eq!(items[0].source, "gauzy");
        assert_eq!(items[0].kind, ArtifactKind::Task);
        assert_eq!(items[0].url, "https://app.gauzy.co/#/pages/tasks/dashboard");
        assert!(items[0].confidence > items[1].confidence);
        assert!(items.iter().all(|i| i.confidence <= CONFIDENCE_CAP));
    }

    #[test]
    fn a_task_already_answered_from_a_link_is_not_inferred_again() {
        let connector = GauzyConnector::from_config(&section()).unwrap();
        let tasks = parse_tasks(ITEMS_FIXTURE).unwrap();
        let linked = HashSet::from(["t1".to_string()]);
        let items = connector.to_context_items(&tasks, "the login redirect fix", &linked);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Write onboarding docs");
    }

    #[test]
    fn jira_style_keys_are_left_to_the_jira_connector() {
        assert!(is_jira_style_key("ABC-123"));
        assert!(is_jira_style_key("A2C-9"));
        assert!(!is_jira_style_key("abc-123"));
        assert!(!is_jira_style_key("ABC-12x"));
        assert!(!is_jira_style_key("ABC"));

        let jira_ref =
            ExtractedRef::phrase(ArtifactKind::Issue, "ABC-123", Some("ABC-123".to_string()));
        let keyless_issue = ExtractedRef::phrase(ArtifactKind::Issue, "the issue", None);
        assert!(!wants_tasks(&[jira_ref]));
        assert!(wants_tasks(&[keyless_issue]));
        // A link is handled by the link path, never by inference.
        assert!(!wants_tasks(&[ExtractedRef::link(
            "https://app.gauzy.co/#/pages/tasks/dashboard"
        )]));
    }

    #[test]
    fn uuid_shape_is_recognised() {
        assert!(is_uuid(TASK_UUID));
        assert!(is_uuid("00000000-0000-0000-0000-000000000000"));
        assert!(!is_uuid("dashboard"));
        assert!(!is_uuid("team"));
        assert!(!is_uuid("0b3f6a1c-7d21-4f8e-9a55"));
        assert!(!is_uuid("0b3f6a1c-7d21-4f8e-9a55-2c1e4b7d9f30-extra"));
        assert!(!is_uuid("zb3f6a1c-7d21-4f8e-9a55-2c1e4b7d9f30"));
        assert!(!is_uuid(""));
    }

    #[test]
    fn link_matcher_accepts_hash_route_and_plain_path_forms() {
        for raw in [
            // Hash route — what the app writes today.
            "https://app.gauzy.co/#/pages/tasks/dashboard/0b3f6a1c-7d21-4f8e-9a55-2c1e4b7d9f30",
            "https://app.gauzy.co/#/pages/tasks/team/0b3f6a1c-7d21-4f8e-9a55-2c1e4b7d9f30",
            // Plain path — the shape if hash routing is dropped.
            "https://app.gauzy.co/pages/tasks/dashboard/0b3f6a1c-7d21-4f8e-9a55-2c1e4b7d9f30",
            // Explicit parameter, in the fragment's query and the URL's.
            "https://app.gauzy.co/#/pages/tasks/dashboard?taskId=0b3f6a1c-7d21-4f8e-9a55-2c1e4b7d9f30",
            "https://app.gauzy.co/pages/tasks/dashboard?task_id=0b3f6a1c-7d21-4f8e-9a55-2c1e4b7d9f30",
            // Host trivia that must not matter.
            "https://www.app.gauzy.co/#/pages/tasks/dashboard/0b3f6a1c-7d21-4f8e-9a55-2c1e4b7d9f30",
            "https://app.gauzy.co:443/#/pages/tasks/dashboard/0b3f6a1c-7d21-4f8e-9a55-2c1e4b7d9f30",
        ] {
            assert_eq!(match_url(APP_HOST, raw), Some(TASK_UUID.to_string()), "{raw}");
        }
    }

    #[test]
    fn link_matcher_rejects_other_hosts_and_routes() {
        for raw in [
            // Another host, even with a matching route.
            "https://app.other.example/#/pages/tasks/dashboard/0b3f6a1c-7d21-4f8e-9a55-2c1e4b7d9f30",
            "https://app.gauzy.co.evil.example/#/pages/tasks/dashboard/0b3f6a1c-7d21-4f8e-9a55-2c1e4b7d9f30",
            "https://github.com/ever-co/ever-async/pull/7",
            // Our host, but no task named: a view is not a guessable task.
            "https://app.gauzy.co/#/pages/tasks/dashboard",
            "https://app.gauzy.co/#/pages/tasks",
            "https://app.gauzy.co/",
            // Right id shape, wrong route.
            "https://app.gauzy.co/#/pages/projects/0b3f6a1c-7d21-4f8e-9a55-2c1e4b7d9f30",
            "ftp://app.gauzy.co/#/pages/tasks/dashboard/0b3f6a1c-7d21-4f8e-9a55-2c1e4b7d9f30",
        ] {
            assert!(match_url(APP_HOST, raw).is_none(), "{raw}");
        }
    }

    #[test]
    fn link_matcher_never_panics_on_malformed_input() {
        for raw in [
            "",
            "   ",
            "not a url",
            "https://",
            "http:///#/pages/tasks/x",
            "javascript:alert(1)",
            "https://app.gauzy.co/#",
            "https://app.gauzy.co/#/pages/tasks/dashboard?taskId=",
            "https://app.gauzy.co/#/pages/tasks/dashboard?taskId=../../admin",
            "https://app.gauzy.co/#?&&=",
        ] {
            assert!(match_url(APP_HOST, raw).is_none(), "{raw}");
        }
    }

    #[test]
    fn linked_task_maps_to_a_context_item_at_link_confidence() {
        let task: GauzyTask = serde_json::from_str(TASK_FIXTURE).unwrap();
        let posted = format!("https://app.gauzy.co/#/pages/tasks/dashboard/{TASK_UUID}");
        // Mirrors what `resolve_links` builds from a fetched task.
        let item = ContextItem {
            source: "gauzy".to_string(),
            kind: ArtifactKind::Task,
            title: task.display_title(),
            url: posted.clone(),
            status: task.status.clone().unwrap_or_default(),
            snippet: String::new(),
            confidence: LINK_CONFIDENCE,
        };
        assert_eq!(item.title, "EVR-42 Fix login redirect");
        assert_eq!(item.status, "in-progress");
        assert_eq!(item.url, posted);
        assert!((item.confidence - 0.95).abs() < f32::EPSILON);
        assert!(item.confidence > CONFIDENCE_CAP);
    }

    #[test]
    fn dedupe_keeps_one_item_per_url_at_the_higher_confidence() {
        let url = format!("https://app.gauzy.co/#/pages/tasks/dashboard/{TASK_UUID}");
        let make = |confidence: f32| ContextItem {
            source: "gauzy".into(),
            kind: ArtifactKind::Task,
            title: "EVR-42 Fix login redirect".into(),
            url: url.clone(),
            status: "in-progress".into(),
            snippet: String::new(),
            confidence,
        };
        let items = dedupe_by_url(vec![make(0.5), make(LINK_CONFIDENCE)]);
        assert_eq!(items.len(), 1);
        assert!((items[0].confidence - LINK_CONFIDENCE).abs() < f32::EPSILON);
    }

    #[tokio::test]
    async fn unmapped_author_resolves_empty() {
        let connector = GauzyConnector::from_config(&section()).unwrap();
        let query = task_query("U_UNMAPPED", "finished my last task");
        let items = connector.resolve(&query).await.unwrap();
        assert!(items.is_empty());
    }

    #[tokio::test]
    async fn non_task_refs_resolve_empty_without_a_mapping_lookup() {
        let connector = GauzyConnector::from_config(&section()).unwrap();
        let mut query = task_query("U0123ABC", "please review the PR");
        query.refs = vec![ExtractedRef::phrase(
            ArtifactKind::PullRequest,
            "the PR",
            None,
        )];
        let items = connector.resolve(&query).await.unwrap();
        assert!(items.is_empty());
    }

    #[tokio::test]
    async fn links_on_other_hosts_resolve_empty_without_a_request() {
        let connector = GauzyConnector::from_config(&section()).unwrap();
        let mut query = task_query("U0123ABC", "see the PR");
        query.refs = vec![
            ExtractedRef::link("https://github.com/ever-co/ever-async/pull/7"),
            ExtractedRef::link("https://yourorg.atlassian.net/browse/EVER-123"),
            ExtractedRef::link("nonsense"),
        ];
        // No Gauzy URL and no task ref: completes without touching the API.
        let items = connector.resolve(&query).await.unwrap();
        assert!(items.is_empty());
    }
}
