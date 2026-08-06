//! Ever Gauzy connector — resolves "my last task" style references into
//! links + status from the author's Gauzy workspace.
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

/// Gauzy cloud API endpoint used when the section has no `base_url`.
const DEFAULT_API_BASE: &str = "https://api.gauzy.co";
/// Gauzy cloud web app used when the section has no `app_base_url`.
const DEFAULT_APP_BASE: &str = "https://app.gauzy.co";
/// Hard ceiling on confidence: user_map and the task filter are hand-mapped
/// approximations until the Gauzy-side integration exists, so this connector
/// can never be certain it found what the author meant.
const CONFIDENCE_CAP: f32 = 0.8;
/// Recency score of the most recently active task; each older task loses
/// [`RECENCY_STEP`], never dropping below [`RECENCY_FLOOR`].
const RECENCY_BASE: f32 = 0.5;
const RECENCY_STEP: f32 = 0.05;
const RECENCY_FLOOR: f32 = 0.1;
/// Weight of title-token overlap with the message text (0..=this).
const OVERLAP_WEIGHT: f32 = 0.4;
/// How many tasks to pull per resolve — the author's short recent tail.
const PAGE_SIZE: &str = "10";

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
pub struct GauzyConnector {
    client: reqwest::Client,
    base_url: String,
    token: String,
    tenant_id: String,
    organization_id: String,
    app_base_url: String,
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
            .field("user_map_len", &self.user_map.len())
            .field("token", &"<redacted>")
            .finish()
    }
}

/// One task as Gauzy returns it; anything beyond `id`/`title` is optional
/// because the payload shape varies across Gauzy versions.
#[derive(Debug, Clone, Deserialize)]
struct GauzyTask {
    #[allow(dead_code)] // Identifies the task once per-task deep links exist.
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

    /// Turn fetched tasks into scored [`ContextItem`]s, best-first. Closed
    /// tasks are dropped; the input order is assumed most-recent-first.
    fn to_context_items(&self, tasks: &[GauzyTask], query_text: &str) -> Vec<ContextItem> {
        // Deep-linking to a single task needs the Gauzy-side integration
        // (routes vary by workspace layout); until then every item points at
        // the tasks dashboard.
        let url = format!("{}/#/pages/tasks/dashboard", self.app_base_url);
        let mut items: Vec<ContextItem> = tasks
            .iter()
            .filter(|t| t.is_open())
            .enumerate()
            .map(|(recency_index, task)| {
                let title = match task.task_number.as_deref() {
                    Some(number) if !number.is_empty() => format!("{number} {}", task.title),
                    _ => task.title.clone(),
                };
                ContextItem {
                    source: "gauzy".to_string(),
                    kind: ArtifactKind::Task,
                    title,
                    url: url.clone(),
                    status: task.status.clone().unwrap_or_default(),
                    snippet: String::new(),
                    confidence: score(recency_index, &task.title, query_text),
                }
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

/// True when the query carries a reference this connector should answer:
/// task refs, and issue refs *without* a Jira-style key (`ABC-123` keys
/// belong to the Jira connector).
fn wants_tasks(refs: &[ExtractedRef]) -> bool {
    refs.iter().any(|r| match r.kind {
        ArtifactKind::Task => true,
        ArtifactKind::Issue => r.key.as_deref().is_none_or(|k| !is_jira_style_key(k)),
        _ => false,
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
        PluginInfo {
            id: "gauzy".to_string(),
            name: "Ever Gauzy".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            kind: PluginKind::Connector,
        }
    }

    async fn resolve(&self, query: &ResolveQuery) -> Result<Vec<ContextItem>> {
        if !wants_tasks(&query.refs) {
            return Ok(Vec::new());
        }
        // No mapping means "not our user" — a normal empty answer, not an
        // error (the mapping table is hand-maintained in the MVP).
        let Some(employee_id) = self.user_map.get(&query.author.id) else {
            tracing::debug!(author = %query.author.id, "gauzy: author has no employee mapping");
            return Ok(Vec::new());
        };
        let tasks = self.fetch_tasks(employee_id).await?;
        let items = self.to_context_items(&tasks, &query.text);
        tracing::debug!(
            fetched = tasks.len(),
            resolved = items.len(),
            "gauzy: resolved task context"
        );
        Ok(items)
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
            refs: vec![ExtractedRef {
                kind: ArtifactKind::Task,
                phrase: "my last task".to_string(),
                key: None,
            }],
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
        let items = connector.to_context_items(&tasks, "pushed a fix for the login redirect flow");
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
    fn jira_style_keys_are_left_to_the_jira_connector() {
        assert!(is_jira_style_key("ABC-123"));
        assert!(is_jira_style_key("A2C-9"));
        assert!(!is_jira_style_key("abc-123"));
        assert!(!is_jira_style_key("ABC-12x"));
        assert!(!is_jira_style_key("ABC"));

        let jira_ref = ExtractedRef {
            kind: ArtifactKind::Issue,
            phrase: "ABC-123".to_string(),
            key: Some("ABC-123".to_string()),
        };
        let keyless_issue = ExtractedRef {
            kind: ArtifactKind::Issue,
            phrase: "the issue".to_string(),
            key: None,
        };
        assert!(!wants_tasks(&[jira_ref]));
        assert!(wants_tasks(&[keyless_issue]));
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
        query.refs = vec![ExtractedRef {
            kind: ArtifactKind::PullRequest,
            phrase: "the PR".to_string(),
            key: None,
        }];
        let items = connector.resolve(&query).await.unwrap();
        assert!(items.is_empty());
    }
}
