//! Ollama provider — models running on hardware you own, over Ollama's
//! OpenAI-compatible endpoint (`http://localhost:11434/v1`).
//!
//! **This is the privacy and offline story.** It needs no API key and talks to
//! a host on your own network, so message text never leaves it: the only
//! provider that can be pointed at conversations nobody is allowed to hand to
//! a vendor, and the only one that still answers with the internet unplugged.
//!
//! That also makes it the right **last entry in a fallback chain**. When the
//! hosted providers ahead of it are rate-limited, down, or out of credit, a
//! local model still returns a verdict, so the pipeline degrades to slower
//! rather than to silent:
//!
//! ```toml
//! [llm]
//! provider = "openrouter"
//! fallback = ["ollama"]
//! ```
//!
//! Only the endpoint, the optional auth header and the timeout are local
//! concerns; the prompts and every reply parse come from
//! `ever-async-llm-shared`, so a local verdict is produced from exactly the
//! same prompt as a hosted one.

use std::time::Duration;

use ever_async_core::{
    async_trait, section_int, section_secret_opt, section_str, AsyncError, Charter, Classification,
    ContextItem, InboundEvent, LlmProvider, ModelInfo, PluginInfo, PluginKind, PluginSection,
    Result,
};
use ever_async_llm_shared::{
    chat_body, classify_system_prompt, classify_user_prompt, clean_rewrite, error_excerpt,
    extract_chat_text, parse_classification, rewrite_system_prompt, rewrite_user_prompt,
};
use serde::Deserialize;
use serde_json::Value;

const DEFAULT_MODEL: &str = "llama3.1:8b";
/// Ollama's OpenAI-compatible surface, not its native `/api/*` one.
const DEFAULT_API_BASE: &str = "http://localhost:11434/v1";
const DEFAULT_MAX_TOKENS: u32 = 512;
/// Local inference on CPU is minutes-slow where a hosted provider is
/// seconds-slow, so the hosted 30s cap would time out a working server.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// [`LlmProvider`] backed by a local (or self-hosted) Ollama server.
pub struct OllamaProvider {
    client: reqwest::Client,
    /// Absent for the normal local case; present only when a reverse proxy in
    /// front of Ollama demands a bearer token.
    api_key: Option<String>,
    model: String,
    api_base: String,
    max_tokens: u32,
}

impl OllamaProvider {
    /// Build from an `[llm.providers.ollama]` config section.
    ///
    /// Keys: `model` (default `llama3.1:8b`), `api_base` (default
    /// `http://localhost:11434/v1`), `max_tokens` (default 512), and the
    /// optional `api_key_env`. No key is required — a bare `[llm.providers.
    /// ollama]` section with nothing in it is a complete configuration.
    pub fn from_config(section: &PluginSection) -> Result<Self> {
        // Optional by design: the local server authenticates nobody. A proxied
        // deployment that does want a token names its env var here.
        let api_key = section_secret_opt(section, "api_key")?;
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

    /// The `Authorization` header value, or `None` when no key is configured.
    /// Kept separate from the request so the header's presence is testable
    /// without the value ever reaching a log line.
    fn authorization(&self) -> Option<String> {
        self.api_key.as_ref().map(|key| format!("Bearer {key}"))
    }

    /// Apply the optional auth header to a request under construction.
    fn authorize(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self.authorization() {
            Some(value) => request.header("authorization", value),
            None => request,
        }
    }

    /// One system + one user turn against `POST {api_base}/chat/completions`.
    async fn complete(&self, system: &str, user: &str, json_mode: bool) -> Result<String> {
        let body = self.chat_request(system, user, json_mode);
        let request = self
            .client
            .post(format!("{}/chat/completions", self.api_base))
            // `.json` sets `content-type: application/json`.
            .json(&body);
        let response = self
            .authorize(request)
            .send()
            .await
            .map_err(|e| request_error("request", &e))?;

        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| AsyncError::Llm(format!("ollama response read failed: {e}")))?;
        if !status.is_success() {
            return Err(AsyncError::Llm(format!(
                "ollama returned {status}: {}",
                error_excerpt(&text)
            )));
        }
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| AsyncError::Llm(format!("ollama response parse failed: {e}")))?;
        extract_chat_text(&value)
    }
}

#[async_trait]
impl LlmProvider for OllamaProvider {
    fn info(&self) -> PluginInfo {
        PluginInfo::new(
            "ollama",
            "Ollama (local)",
            env!("CARGO_PKG_VERSION"),
            PluginKind::Llm,
        )
        .with_model(self.model.clone())
    }

    async fn classify(&self, event: &InboundEvent, charter: &Charter) -> Result<Classification> {
        // json mode is requested even though small local models honour
        // `response_format` unreliably — it costs nothing when ignored, and
        // `parse_classification` already tolerates the fences and prose those
        // models wrap the object in, so the reply stays readable either way.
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
            "ollama classified message"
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
        let request = self.client.get(format!("{}/models", self.api_base));
        let response = self
            .authorize(request)
            .send()
            .await
            .map_err(|e| request_error("model list request", &e))?;

        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| AsyncError::Llm(format!("ollama model list read failed: {e}")))?;
        if !status.is_success() {
            return Err(AsyncError::Llm(format!(
                "ollama model list returned {status}: {}",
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

/// Map Ollama's OpenAI-style catalogue into [`ModelInfo`]. The ids are pulled
/// tags (`llama3.1:8b`); no context window or pricing is published, so the id
/// doubles as the label.
fn models_from_list(raw: &str) -> Result<Vec<ModelInfo>> {
    let parsed: ModelListResponse = serde_json::from_str(raw)
        .map_err(|e| AsyncError::Llm(format!("ollama model list parse failed: {e}")))?;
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

/// Turn a transport failure into an [`AsyncError::Llm`].
///
/// The usual Ollama failure is not a bad request but no server at all, and
/// "connection refused" is a symptom the operator has to translate — so a
/// connect error carries the fix instead.
fn request_error(context: &str, err: &reqwest::Error) -> AsyncError {
    if err.is_connect() {
        AsyncError::Llm(format!(
            "ollama {context} could not reach the server: {err} \
             (is `ollama serve` running, and is `api_base` pointing at it?)"
        ))
    } else {
        AsyncError::Llm(format!("ollama {context} failed: {err}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::toml;

    /// Shared across tests on purpose: tests run in parallel threads and the
    /// environment is process-wide, so one name with one value cannot race.
    const KEY_ENV: &str = "EVER_ASYNC_TEST_OLLAMA_API_KEY";
    const KEY_VALUE: &str = "proxy-test-key";

    fn section(src: &str) -> PluginSection {
        toml::from_str(src).expect("test section parses")
    }

    fn provider(src: &str) -> OllamaProvider {
        OllamaProvider::from_config(&section(src)).expect("provider builds")
    }

    #[test]
    fn from_config_needs_nothing_at_all() {
        let p = provider("");
        assert_eq!(p.model, DEFAULT_MODEL);
        assert_eq!(p.api_base, DEFAULT_API_BASE);
        assert_eq!(p.max_tokens, DEFAULT_MAX_TOKENS);
        assert!(p.api_key.is_none());
    }

    #[test]
    fn from_config_honors_overrides_and_trims_the_base_url() {
        let p = provider(
            "model = \"qwen3:14b\"\n\
             api_base = \"http://gpu-box.lan:11434/v1/\"\n\
             max_tokens = 2048\n",
        );
        assert_eq!(p.model, "qwen3:14b");
        assert_eq!(p.api_base, "http://gpu-box.lan:11434/v1");
        assert_eq!(p.max_tokens, 2048);
    }

    #[test]
    fn no_authorization_header_without_a_configured_key() {
        assert!(provider("").authorization().is_none());
    }

    #[test]
    fn authorization_header_is_sent_when_a_proxy_needs_one() {
        std::env::set_var(KEY_ENV, KEY_VALUE);
        let p = provider(&format!("api_key_env = \"{KEY_ENV}\"\n"));
        assert_eq!(p.authorization(), Some(format!("Bearer {KEY_VALUE}")));
    }

    #[test]
    fn a_named_but_unset_env_var_is_a_config_error() {
        // Naming a variable is a promise it exists; silently running keyless
        // would send unauthenticated requests to a proxy that will reject them.
        // The provider implements neither `Debug` nor `Clone` — a derived
        // `Debug` would print the key — so this destructures rather than
        // calling `unwrap_err()`, which would demand `Self: Debug`.
        let Err(err) = OllamaProvider::from_config(&section(
            "api_key_env = \"EVER_ASYNC_TEST_OLLAMA_ABSENT\"\n",
        )) else {
            panic!("an unset env var must not build");
        };
        let AsyncError::Config(message) = err else {
            panic!("expected a Config error");
        };
        assert!(message.contains("EVER_ASYNC_TEST_OLLAMA_ABSENT"));
        assert!(!message.contains(KEY_VALUE));
    }

    #[test]
    fn chat_request_carries_the_model_the_cap_and_both_turns() {
        let body = provider("").chat_request("system text", "user text", false);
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
        let body = provider("").chat_request("system text", "user text", true);
        assert_eq!(body["response_format"]["type"], "json_object");
    }

    #[test]
    fn models_from_list_maps_pulled_tags_to_selectable_models() {
        let fixture = r#"{
            "object": "list",
            "data": [
                { "id": "llama3.1:8b", "object": "model", "owned_by": "library" },
                { "id": "qwen3:14b", "object": "model", "owned_by": "library" }
            ]
        }"#;
        let models = models_from_list(fixture).expect("catalogue parses");
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["llama3.1:8b", "qwen3:14b"]);
        assert_eq!(models[0].name, "llama3.1:8b");
        assert!(models[0].context_length.is_none());
        assert!(models[0].pricing.is_none());
    }

    #[test]
    fn models_from_list_tolerates_an_empty_catalogue_but_not_a_wrong_shape() {
        assert!(models_from_list(r#"{"object":"list"}"#)
            .expect("missing data is an empty catalogue")
            .is_empty());
        let err = models_from_list("<html>404</html>").unwrap_err();
        assert!(matches!(err, AsyncError::Llm(_)));
    }

    #[test]
    fn info_reports_the_registry_id_kind_and_selected_model() {
        let info = provider("").info();
        assert_eq!(info.id, "ollama");
        assert_eq!(info.name, "Ollama (local)");
        assert_eq!(info.kind, PluginKind::Llm);
        assert_eq!(info.model.as_deref(), Some(DEFAULT_MODEL));
    }
}
