//! xAI Grok provider — classification and rewrite suggestions over the
//! OpenAI-compatible chat-completions API at `api.x.ai`.
//!
//! xAI speaks the same wire shape as OpenAI, so this crate is little more than
//! an endpoint and an auth header. Both prompts, the request body and every
//! reply parse come from `ever-async-llm-shared`: a provider that invented its
//! own prompt would make the fallback chain change its mind about a message
//! purely by moving down a rung, which is the one thing the chain must not do.
//!
//! Malformed replies are errors, never guesses — the pipeline reads an LLM
//! error as "no opinion" and falls back to heuristics.

use std::time::Duration;

use ever_async_core::{
    async_trait, section_int, section_secret, section_str, AsyncError, Charter, Classification,
    ContextItem, InboundEvent, LlmProvider, ModelInfo, PluginInfo, PluginKind, PluginSection,
    Result,
};
use ever_async_llm_shared::{
    chat_body, classify_system_prompt, classify_user_prompt, clean_rewrite, error_excerpt,
    extract_chat_text, parse_classification, rewrite_system_prompt, rewrite_user_prompt,
};
use serde::Deserialize;
use serde_json::Value;

const DEFAULT_MODEL: &str = "grok-4";
const DEFAULT_API_BASE: &str = "https://api.x.ai/v1";
const DEFAULT_MAX_TOKENS: u32 = 512;
/// Hosted inference answers in seconds; a longer wait is a stuck request, and
/// the pipeline would rather fall back than hold a nudge open.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// [`LlmProvider`] backed by xAI's chat-completions API.
pub struct GrokProvider {
    client: reqwest::Client,
    api_key: String,
    model: String,
    api_base: String,
    max_tokens: u32,
}

impl GrokProvider {
    /// Build from an `[llm.providers.grok]` config section.
    ///
    /// Keys: `api_key_env` (required — names the env var holding the key; the
    /// key itself never lives in the file), `model` (default `grok-4`),
    /// `api_base` (default `https://api.x.ai/v1`), `max_tokens` (default 512).
    pub fn from_config(section: &PluginSection) -> Result<Self> {
        let api_key = section_secret(section, "api_key")?;
        let model = section_str(section, "model").unwrap_or_else(|| DEFAULT_MODEL.to_string());
        let api_base = section_str(section, "api_base")
            .unwrap_or_else(|| DEFAULT_API_BASE.to_string())
            .trim_end_matches('/')
            .to_string();
        let max_tokens = section_int(section, "max_tokens")
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(DEFAULT_MAX_TOKENS);
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|e| AsyncError::Http(format!("build http client: {e}")))?;
        Ok(Self {
            client,
            api_key,
            model,
            api_base,
            max_tokens,
        })
    }

    /// Request body for one turn. `json_mode` is on for the classifier only —
    /// a rewrite is prose the author posts verbatim.
    fn chat_request(&self, system: &str, user: &str, json_mode: bool) -> Value {
        chat_body(&self.model, system, user, self.max_tokens, json_mode)
    }

    /// The `Authorization` header value. Kept separate from the request so the
    /// header shape is testable without the value ever reaching a log line.
    fn authorization(&self) -> String {
        format!("Bearer {}", self.api_key)
    }

    /// One system + one user turn against `POST {api_base}/chat/completions`.
    /// Errors carry the status and a capped body excerpt — never the key.
    async fn complete(&self, system: &str, user: &str, json_mode: bool) -> Result<String> {
        let body = self.chat_request(system, user, json_mode);
        let response = self
            .client
            .post(format!("{}/chat/completions", self.api_base))
            .header("authorization", self.authorization())
            // `.json` sets `content-type: application/json`.
            .json(&body)
            .send()
            .await
            .map_err(|e| AsyncError::Llm(format!("grok request failed: {e}")))?;

        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| AsyncError::Llm(format!("grok response read failed: {e}")))?;
        if !status.is_success() {
            return Err(AsyncError::Llm(format!(
                "grok returned {status}: {}",
                error_excerpt(&text)
            )));
        }
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| AsyncError::Llm(format!("grok response parse failed: {e}")))?;
        extract_chat_text(&value)
    }
}

#[async_trait]
impl LlmProvider for GrokProvider {
    fn info(&self) -> PluginInfo {
        PluginInfo::new(
            "grok",
            "xAI Grok",
            env!("CARGO_PKG_VERSION"),
            PluginKind::Llm,
        )
        .with_model(self.model.clone())
    }

    async fn classify(&self, event: &InboundEvent, charter: &Charter) -> Result<Classification> {
        let reply = self
            .complete(
                &classify_system_prompt(charter),
                &classify_user_prompt(event),
                true,
            )
            .await?;
        let classification = parse_classification(&reply)?;
        tracing::debug!(
            verdict = ?classification.verdict,
            confidence = classification.confidence,
            "grok classified message"
        );
        Ok(classification)
    }

    async fn suggest_rewrite(
        &self,
        event: &InboundEvent,
        context: &[ContextItem],
        charter: &Charter,
    ) -> Result<String> {
        let reply = self
            .complete(
                &rewrite_system_prompt(charter),
                &rewrite_user_prompt(event, context),
                false,
            )
            .await?;
        Ok(clean_rewrite(&reply))
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        let response = self
            .client
            .get(format!("{}/models", self.api_base))
            .header("authorization", self.authorization())
            .send()
            .await
            .map_err(|e| AsyncError::Llm(format!("grok model list request failed: {e}")))?;

        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| AsyncError::Llm(format!("grok model list read failed: {e}")))?;
        if !status.is_success() {
            return Err(AsyncError::Llm(format!(
                "grok model list returned {status}: {}",
                error_excerpt(&text)
            )));
        }
        models_from_list(&text)
    }
}

/// Wire shape of `GET /models` — only the field we read.
#[derive(Deserialize)]
struct ModelListResponse {
    #[serde(default)]
    data: Vec<ModelEntry>,
}

#[derive(Deserialize)]
struct ModelEntry {
    id: String,
}

/// Map an OpenAI-style catalogue into [`ModelInfo`]. xAI publishes neither a
/// context window nor pricing here, so the id doubles as the label.
fn models_from_list(raw: &str) -> Result<Vec<ModelInfo>> {
    let parsed: ModelListResponse = serde_json::from_str(raw)
        .map_err(|e| AsyncError::Llm(format!("grok model list parse failed: {e}")))?;
    Ok(parsed
        .data
        .into_iter()
        .map(|entry| ModelInfo {
            name: entry.id.clone(),
            id: entry.id,
            context_length: None,
            pricing: None,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::toml;

    /// Shared across tests on purpose: tests run in parallel threads and the
    /// environment is process-wide, so one name with one value cannot race.
    const KEY_ENV: &str = "EVER_ASYNC_TEST_GROK_API_KEY";
    const KEY_VALUE: &str = "xai-test-key";

    fn section(src: &str) -> PluginSection {
        toml::from_str(src).expect("test section parses")
    }

    fn provider(src: &str) -> GrokProvider {
        std::env::set_var(KEY_ENV, KEY_VALUE);
        GrokProvider::from_config(&section(src)).expect("provider builds")
    }

    fn minimal() -> GrokProvider {
        provider(&format!("api_key_env = \"{KEY_ENV}\"\n"))
    }

    #[test]
    fn from_config_fills_in_defaults() {
        let p = minimal();
        assert_eq!(p.model, DEFAULT_MODEL);
        assert_eq!(p.api_base, DEFAULT_API_BASE);
        assert_eq!(p.max_tokens, DEFAULT_MAX_TOKENS);
    }

    #[test]
    fn from_config_honors_overrides_and_trims_the_base_url() {
        let p = provider(&format!(
            "api_key_env = \"{KEY_ENV}\"\n\
             model = \"grok-4-fast\"\n\
             api_base = \"https://gateway.internal/v1/\"\n\
             max_tokens = 1024\n"
        ));
        assert_eq!(p.model, "grok-4-fast");
        assert_eq!(p.api_base, "https://gateway.internal/v1");
        assert_eq!(p.max_tokens, 1024);
    }

    // The provider deliberately implements neither `Debug` nor `Clone`: a
    // derived `Debug` would print the API key. Hence `let Err(..) = ..` here
    // rather than `unwrap_err()`, which would demand `Self: Debug`.

    #[test]
    fn from_config_requires_the_api_key() {
        let Err(err) = GrokProvider::from_config(&section("model = \"grok-4\"\n")) else {
            panic!("a section without `api_key_env` must not build");
        };
        assert!(matches!(err, AsyncError::Config(_)));
    }

    #[test]
    fn from_config_reports_an_unset_env_var_without_naming_a_value() {
        let Err(err) =
            GrokProvider::from_config(&section("api_key_env = \"EVER_ASYNC_TEST_GROK_ABSENT\"\n"))
        else {
            panic!("an unset env var must not build");
        };
        let AsyncError::Config(message) = err else {
            panic!("expected a Config error");
        };
        assert!(message.contains("EVER_ASYNC_TEST_GROK_ABSENT"));
        assert!(!message.contains(KEY_VALUE));
    }

    #[test]
    fn authorization_is_a_bearer_of_the_configured_key() {
        assert_eq!(minimal().authorization(), format!("Bearer {KEY_VALUE}"));
    }

    #[test]
    fn chat_request_carries_the_model_the_cap_and_both_turns() {
        let body = minimal().chat_request("system text", "user text", false);
        assert_eq!(body["model"], DEFAULT_MODEL);
        assert_eq!(body["max_tokens"], DEFAULT_MAX_TOKENS);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][0]["content"], "system text");
        assert_eq!(body["messages"][1]["role"], "user");
        assert_eq!(body["messages"][1]["content"], "user text");
        // A rewrite is prose: json mode must be off.
        assert!(body.get("response_format").is_none());
    }

    #[test]
    fn chat_request_asks_for_json_when_classifying() {
        let body = minimal().chat_request("system text", "user text", true);
        assert_eq!(body["response_format"]["type"], "json_object");
    }

    #[test]
    fn models_from_list_maps_ids_to_selectable_models() {
        let fixture = r#"{
            "object": "list",
            "data": [
                { "id": "grok-4", "object": "model", "owned_by": "xai" },
                { "id": "grok-4-fast", "object": "model", "owned_by": "xai" }
            ]
        }"#;
        let models = models_from_list(fixture).expect("catalogue parses");
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["grok-4", "grok-4-fast"]);
        // No published catalogue metadata, so the id is also the label.
        assert_eq!(models[0].name, "grok-4");
        assert!(models[0].context_length.is_none());
        assert!(models[0].pricing.is_none());
    }

    #[test]
    fn models_from_list_tolerates_an_empty_catalogue_but_not_a_wrong_shape() {
        assert!(models_from_list(r#"{"object":"list"}"#)
            .expect("missing data is an empty catalogue")
            .is_empty());
        let err = models_from_list("not json at all").unwrap_err();
        assert!(matches!(err, AsyncError::Llm(_)));
    }

    #[test]
    fn info_reports_the_registry_id_kind_and_selected_model() {
        let info = minimal().info();
        assert_eq!(info.id, "grok");
        assert_eq!(info.name, "xAI Grok");
        assert_eq!(info.kind, PluginKind::Llm);
        assert_eq!(info.model.as_deref(), Some(DEFAULT_MODEL));
    }
}
