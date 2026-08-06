//! Novu notify provider — one workflow trigger, multi-channel fan-out.
//!
//! Use this for delivery that must happen *outside* the originating channel:
//! weekly digests, and nudge fallbacks when a user is not reachable
//! in-channel. Each [`Notification`] becomes a single Novu workflow trigger;
//! Novu Connect then fans it out to whatever channels the workspace
//! configured there (Slack, Teams, email) per subscriber preferences, so
//! Ever Async never needs per-channel egress logic. Like every plugin, this
//! crate depends only on `ever-async-core` — the core never depends on it.

use ever_async_core::{
    async_trait, section_secret, section_str, AsyncError, Notification, NotifyProvider, PluginInfo,
    PluginKind, PluginSection, Result,
};
use serde::Serialize;

/// Novu cloud API endpoint used when the section has no `api_base`.
const DEFAULT_API_BASE: &str = "https://api.novu.co";
/// Workflow identifier used when the section has no `workflow`.
const DEFAULT_WORKFLOW: &str = "ever-async";
/// Longest error-body excerpt quoted in an [`AsyncError::Notify`].
const BODY_EXCERPT_CHARS: usize = 200;

/// [`NotifyProvider`] backed by the Novu events API.
///
/// Configured from a `[notify.novu]` section:
///
/// ```toml
/// [notify.novu]
/// api_key_env = "NOVU_API_KEY"          # secret lives in the environment
/// api_base = "https://api.novu.co"      # optional, this is the default
/// workflow = "ever-async"               # optional, this is the default
/// ```
pub struct NovuProvider {
    client: reqwest::Client,
    api_key: String,
    api_base: String,
    workflow: String,
}

// Manual impl: never expose `api_key`, even in debug output.
impl std::fmt::Debug for NovuProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NovuProvider")
            .field("api_base", &self.api_base)
            .field("workflow", &self.workflow)
            .field("api_key", &"<redacted>")
            .finish()
    }
}

impl NovuProvider {
    /// Build a provider from its plugin section. Fails with
    /// [`AsyncError::Config`] when the `api_key` secret cannot be resolved.
    pub fn from_config(section: &PluginSection) -> Result<Self> {
        let api_key = section_secret(section, "api_key")?;
        let api_base = section_str(section, "api_base")
            .unwrap_or_else(|| DEFAULT_API_BASE.to_string())
            .trim_end_matches('/')
            .to_string();
        let workflow =
            section_str(section, "workflow").unwrap_or_else(|| DEFAULT_WORKFLOW.to_string());
        Ok(Self {
            client: reqwest::Client::new(),
            api_key,
            api_base,
            workflow,
        })
    }
}

/// Body of `POST /v1/events/trigger` — Novu's workflow trigger call.
#[derive(Debug, Serialize)]
struct TriggerRequest<'a> {
    /// Workflow identifier ("name" in Novu's API).
    name: &'a str,
    to: TriggerTo<'a>,
    payload: TriggerPayload<'a>,
}

#[derive(Debug, Serialize)]
struct TriggerTo<'a> {
    #[serde(rename = "subscriberId")]
    subscriber_id: &'a str,
}

#[derive(Debug, Serialize)]
struct TriggerPayload<'a> {
    topic: &'a str,
    title: &'a str,
    body: &'a str,
}

fn trigger_body<'a>(workflow: &'a str, notification: &'a Notification) -> TriggerRequest<'a> {
    TriggerRequest {
        name: workflow,
        to: TriggerTo {
            subscriber_id: &notification.recipient,
        },
        payload: TriggerPayload {
            topic: &notification.topic,
            title: &notification.title,
            body: &notification.body,
        },
    }
}

/// First [`BODY_EXCERPT_CHARS`] chars of an error body, char-boundary safe.
fn excerpt(body: &str) -> String {
    let mut out: String = body.chars().take(BODY_EXCERPT_CHARS).collect();
    if body.chars().count() > BODY_EXCERPT_CHARS {
        out.push('…');
    }
    out
}

#[async_trait]
impl NotifyProvider for NovuProvider {
    fn info(&self) -> PluginInfo {
        PluginInfo {
            id: "novu".to_string(),
            name: "Novu".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            kind: PluginKind::Notify,
        }
    }

    async fn deliver(&self, notification: &Notification) -> Result<()> {
        let url = format!("{}/v1/events/trigger", self.api_base);
        let response = self
            .client
            .post(&url)
            .header("Authorization", format!("ApiKey {}", self.api_key))
            .json(&trigger_body(&self.workflow, notification))
            .send()
            .await
            .map_err(|e| AsyncError::Notify(format!("novu trigger request failed: {e}")))?;

        let status = response.status();
        if status.is_success() {
            tracing::debug!(
                topic = %notification.topic,
                workflow = %self.workflow,
                "novu trigger accepted"
            );
            return Ok(());
        }
        let body = response.text().await.unwrap_or_default();
        Err(AsyncError::Notify(format!(
            "novu trigger returned {status}: {}",
            excerpt(&body)
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::toml;
    use serde_json::json;

    fn notification() -> Notification {
        Notification {
            topic: "weekly_digest".to_string(),
            recipient: "user-42".to_string(),
            title: "Your async week".to_string(),
            body: "3 threads resolved, 1 nudge pending.".to_string(),
        }
    }

    #[test]
    fn trigger_body_serializes_to_expected_json() {
        let n = notification();
        let value = serde_json::to_value(trigger_body("ever-async", &n)).unwrap();
        assert_eq!(
            value,
            json!({
                "name": "ever-async",
                "to": { "subscriberId": "user-42" },
                "payload": {
                    "topic": "weekly_digest",
                    "title": "Your async week",
                    "body": "3 threads resolved, 1 nudge pending."
                }
            })
        );
    }

    #[test]
    fn trigger_body_uses_configured_workflow_name() {
        let n = notification();
        let value = serde_json::to_value(trigger_body("custom-digest", &n)).unwrap();
        assert_eq!(value["name"], "custom-digest");
    }

    #[test]
    fn from_config_applies_defaults_and_trims_trailing_slash() {
        // Unique env var name: tests in this binary run in parallel.
        std::env::set_var("NOVU_TEST_API_KEY_A7F3", "sekret");
        let section: PluginSection = toml::from_str(
            r#"
            api_key_env = "NOVU_TEST_API_KEY_A7F3"
            api_base = "https://novu.example.com/"
            "#,
        )
        .unwrap();
        let provider = NovuProvider::from_config(&section).unwrap();
        assert_eq!(provider.api_base, "https://novu.example.com");
        assert_eq!(provider.workflow, DEFAULT_WORKFLOW);
    }

    #[test]
    fn from_config_missing_secret_is_a_config_error() {
        let section: PluginSection = toml::Table::new();
        let err = NovuProvider::from_config(&section).unwrap_err();
        assert!(matches!(err, AsyncError::Config(_)));
    }

    #[test]
    fn excerpt_truncates_long_bodies() {
        let long = "x".repeat(500);
        let cut = excerpt(&long);
        assert_eq!(cut.chars().count(), BODY_EXCERPT_CHARS + 1);
        assert!(cut.ends_with('…'));
        assert_eq!(excerpt("short"), "short");
    }
}
