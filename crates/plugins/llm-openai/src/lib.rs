//! # ever-async-llm-openai
//!
//! OpenAI provider — classification of the ambiguous middle and rewrite
//! suggestions, over `POST {api_base}/chat/completions`.
//!
//! Only the HTTP shape lives here. The prompts, the strict-JSON parsing of the
//! classifier reply and the rewrite cleanup all come from
//! `ever-async-llm-shared`, so every provider asks the same questions and reads
//! the answers the same way; swapping providers must not change verdicts.
//!
//! The same code drives Azure OpenAI and any OpenAI-compatible gateway — point
//! `api_base` at the deployment URL. Errors carry the status and a capped body
//! excerpt, never the API key.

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

/// Classification is high-volume and low-difficulty, so the small fast model
/// is the right default; a rewrite is one message, not an essay.
const DEFAULT_MODEL: &str = "gpt-5-mini";
const DEFAULT_API_BASE: &str = "https://api.openai.com/v1";
const DEFAULT_MAX_TOKENS: u32 = 512;
/// Below the floor the classifier's JSON gets truncated mid-object; above the
/// ceiling a runaway reply costs money without saying anything more.
const MIN_MAX_TOKENS: i64 = 64;
const MAX_MAX_TOKENS: i64 = 4096;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Selects the billing/rate-limit org when the key belongs to several.
const ORG_HEADER: &str = "OpenAI-Organization";
/// `GET /models` lists everything the account can reach, most of which cannot
/// answer a chat completion. Offering those in the picker only breaks configs.
const NON_CHAT_PREFIXES: &[&str] = &["text-embedding", "whisper", "tts", "dall-e"];

/// [`LlmProvider`] backed by the OpenAI chat-completions API.
///
/// Deliberately not `Debug`: the struct holds the API key, and a derived
/// `Debug` is how a secret reaches a log line by accident.
pub struct OpenAiProvider {
    client: reqwest::Client,
    api_key: String,
    model: String,
    api_base: String,
    max_tokens: u32,
    organization: Option<String>,
}

impl OpenAiProvider {
    /// Build from an `[llm.providers.openai]` config section.
    ///
    /// Keys:
    /// - `api_key_env` (**required**) — names the environment variable holding
    ///   the key; the key itself never appears in the config file.
    /// - `model` — default [`DEFAULT_MODEL`]. Any chat model id the account can
    ///   reach works (`gpt-5`, `gpt-4.1-mini`, an Azure deployment name, …);
    ///   the default is a cheap fast model chosen for high-volume
    ///   classification, so **set this explicitly** rather than inheriting it.
    /// - `api_base` — default [`DEFAULT_API_BASE`], trailing slash trimmed.
    ///   Point it at an Azure OpenAI deployment URL to run on Azure, or at any
    ///   OpenAI-compatible gateway.
    /// - `max_tokens` — default 512, clamped to `64..=4096`.
    /// - `organization` — optional, sent as the `OpenAI-Organization` header.
    pub fn from_config(section: &PluginSection) -> Result<Self> {
        let api_key = section_secret(section, "api_key")?;
        let model = section_str(section, "model").unwrap_or_else(|| DEFAULT_MODEL.to_string());
        let api_base = section_str(section, "api_base")
            .unwrap_or_else(|| DEFAULT_API_BASE.to_string())
            .trim_end_matches('/')
            .to_string();
        let max_tokens = section_int(section, "max_tokens")
            .map(|v| v.clamp(MIN_MAX_TOKENS, MAX_MAX_TOKENS))
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(DEFAULT_MAX_TOKENS);
        let organization = section_str(section, "organization");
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
            organization,
        })
    }

    /// Attach auth to a request. Kept in one place so no call site can forget
    /// the organization header — or log the key.
    fn authed(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let request = request.bearer_auth(&self.api_key);
        match &self.organization {
            Some(org) => request.header(ORG_HEADER, org),
            None => request,
        }
    }

    /// Post a chat-completions body and return `choices[0].message.content`.
    async fn chat(&self, body: &Value) -> Result<String> {
        let url = format!("{}/chat/completions", self.api_base);
        let response = self
            .authed(self.client.post(&url))
            // `.json` sets `content-type: application/json`.
            .json(body)
            .send()
            .await
            .map_err(|e| AsyncError::Llm(format!("openai request failed: {e}")))?;

        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| AsyncError::Llm(format!("openai response read failed: {e}")))?;
        if !status.is_success() {
            return Err(http_error("chat/completions", status, &text));
        }
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| AsyncError::Llm(format!("openai response was not JSON: {e}")))?;
        extract_chat_text(&value)
    }

    /// The classifier request: shared prompts, JSON mode on — the reply must be
    /// machine-readable or the pipeline falls back to heuristics.
    fn classify_body(&self, event: &InboundEvent, charter: &Charter) -> Value {
        chat_body(
            &self.model,
            &classify_system_prompt(charter),
            &classify_user_prompt(event),
            self.max_tokens,
            true,
        )
    }

    /// The rewrite request. JSON mode stays **off**: a rewrite is prose the
    /// author posts verbatim.
    fn rewrite_body(
        &self,
        event: &InboundEvent,
        context: &[ContextItem],
        charter: &Charter,
    ) -> Value {
        chat_body(
            &self.model,
            &rewrite_system_prompt(charter),
            &rewrite_user_prompt(event, context),
            self.max_tokens,
            false,
        )
    }
}

#[async_trait]
impl LlmProvider for OpenAiProvider {
    fn info(&self) -> PluginInfo {
        PluginInfo::new(
            "openai",
            "OpenAI",
            env!("CARGO_PKG_VERSION"),
            PluginKind::Llm,
        )
        .with_model(&self.model)
    }

    async fn classify(&self, event: &InboundEvent, charter: &Charter) -> Result<Classification> {
        let reply = self.chat(&self.classify_body(event, charter)).await?;
        let classification = parse_classification(&reply)?;
        tracing::debug!(
            verdict = ?classification.verdict,
            confidence = classification.confidence,
            "openai classified message"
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
            .chat(&self.rewrite_body(event, context, charter))
            .await?;
        Ok(clean_rewrite(&reply))
    }

    /// The account's chat models, sorted, for the dashboard's model picker.
    ///
    /// Failures are returned rather than swallowed into an empty list: an empty
    /// picker and a rejected key look identical to an operator otherwise.
    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        let url = format!("{}/models", self.api_base);
        let response = self
            .authed(self.client.get(&url))
            .send()
            .await
            .map_err(|e| AsyncError::Llm(format!("openai model list request failed: {e}")))?;

        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| AsyncError::Llm(format!("openai model list read failed: {e}")))?;
        if !status.is_success() {
            return Err(http_error("models", status, &text));
        }
        models_from_catalog(&text)
    }
}

/// Wire shape of `GET /models` — only the field we read.
#[derive(Deserialize)]
struct ModelCatalog {
    #[serde(default)]
    data: Vec<CatalogEntry>,
}

#[derive(Deserialize)]
struct CatalogEntry {
    #[serde(default)]
    id: String,
}

/// Turn a `/models` body into picker entries: chat ids only, sorted by id.
///
/// OpenAI publishes neither context length nor pricing here, so both stay
/// `None` — the dashboard shows what the API actually said.
fn models_from_catalog(raw: &str) -> Result<Vec<ModelInfo>> {
    let catalog: ModelCatalog = serde_json::from_str(raw)
        .map_err(|e| AsyncError::Llm(format!("openai model list was not JSON: {e}")))?;
    let mut models: Vec<ModelInfo> = catalog
        .data
        .into_iter()
        .filter(|entry| !entry.id.is_empty() && is_chat_model(&entry.id))
        .map(|entry| ModelInfo {
            name: entry.id.clone(),
            id: entry.id,
            context_length: None,
            pricing: None,
        })
        .collect();
    models.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(models)
}

/// Prefix match, not an allowlist: unknown *new* chat models must keep showing
/// up in the picker without a code change.
fn is_chat_model(id: &str) -> bool {
    !NON_CHAT_PREFIXES
        .iter()
        .any(|prefix| id.starts_with(prefix))
}

/// Non-2xx responses become an [`AsyncError::Llm`] carrying the endpoint, the
/// status and a capped body excerpt — enough to debug a rejected key or a bad
/// model id, never the whole HTML error page.
fn http_error(endpoint: &str, status: reqwest::StatusCode, body: &str) -> AsyncError {
    AsyncError::Llm(format!(
        "openai {endpoint} returned {status}: {}",
        error_excerpt(body)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::chrono::Utc;
    use ever_async_core::toml;
    use ever_async_core::{ArtifactKind, UserRef};

    /// A provider with no network behind it — every test here is offline.
    fn provider(model: &str, max_tokens: u32) -> OpenAiProvider {
        OpenAiProvider {
            client: reqwest::Client::new(),
            api_key: "unit-test-key".to_string(),
            model: model.to_string(),
            api_base: DEFAULT_API_BASE.to_string(),
            max_tokens,
            organization: None,
        }
    }

    fn event(text: &str) -> InboundEvent {
        InboundEvent {
            connection_id: None,
            tenant: ever_async_core::DEFAULT_TENANT.into(),
            channel: "slack".into(),
            workspace: "T1".into(),
            conversation: "C1".into(),
            message_id: "1700000000.000100".into(),
            thread_root: None,
            author: UserRef {
                id: "U1".into(),
                display_name: "ada".into(),
                is_bot: false,
            },
            text: text.into(),
            links: Vec::new(),
            mentions: Vec::new(),
            is_edit: false,
            received_at: Utc::now(),
        }
    }

    fn section(toml_src: &str) -> PluginSection {
        toml::from_str(toml_src).expect("test section parses")
    }

    #[test]
    fn classify_body_is_a_json_mode_two_turn_chat_request() {
        let body = provider("gpt-5-mini", 512).classify_body(&event("ping"), &Charter::default());

        assert_eq!(body["model"], "gpt-5-mini");
        assert_eq!(body["max_tokens"], 512);
        // JSON mode is what makes the reply machine-readable.
        assert_eq!(body["response_format"]["type"], "json_object");
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["role"], "user");

        let system = body["messages"][0]["content"].as_str().unwrap();
        let user = body["messages"][1]["content"].as_str().unwrap();
        // The prompts must be the shared ones, not a local re-invention.
        assert_eq!(system, classify_system_prompt(&Charter::default()));
        assert_eq!(user, classify_user_prompt(&event("ping")));
        assert!(user.contains("ping"));
    }

    #[test]
    fn rewrite_body_never_asks_for_json_mode() {
        let charter = Charter::default();
        let ev = event("can someone look at this?");
        let items = vec![ContextItem {
            source: "github".into(),
            kind: ArtifactKind::PullRequest,
            title: "Add nudge buttons".into(),
            url: "https://github.com/ever-co/ever-async/pull/7".into(),
            status: "open".into(),
            snippet: String::new(),
            confidence: 0.8,
        }];
        let body = provider("gpt-5", 1024).rewrite_body(&ev, &items, &charter);

        assert_eq!(body["model"], "gpt-5");
        assert_eq!(body["max_tokens"], 1024);
        // A rewrite is prose the author posts verbatim; JSON mode would ruin it.
        assert!(body.get("response_format").is_none());
        assert_eq!(
            body["messages"][0]["content"].as_str().unwrap(),
            rewrite_system_prompt(&charter)
        );
        assert!(body["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("Add nudge buttons"));
    }

    #[test]
    fn non_2xx_responses_carry_the_status_and_a_capped_excerpt() {
        let body = format!("{}{}", "x".repeat(5_000), "TAIL");
        let AsyncError::Llm(message) = http_error(
            "chat/completions",
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            &body,
        ) else {
            panic!("expected an Llm error");
        };
        assert!(message.contains("429"));
        assert!(message.contains("chat/completions"));
        // Excerpted, not the whole page.
        assert!(!message.contains("TAIL"));
        assert!(message.chars().count() < 400);
    }

    #[test]
    fn model_catalog_keeps_chat_ids_sorted_and_drops_the_rest() {
        let fixture = r#"{
            "object": "list",
            "data": [
                { "id": "gpt-5", "object": "model" },
                { "id": "whisper-1", "object": "model" },
                { "id": "gpt-4.1-mini", "object": "model" },
                { "id": "text-embedding-3-small", "object": "model" },
                { "id": "dall-e-3", "object": "model" },
                { "id": "tts-1-hd", "object": "model" },
                { "id": "gpt-5-mini", "object": "model" },
                { "id": "", "object": "model" }
            ]
        }"#;
        let models = models_from_catalog(fixture).expect("fixture parses");

        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["gpt-4.1-mini", "gpt-5", "gpt-5-mini"]);
        // Name falls back to the id; OpenAI publishes no label here.
        assert_eq!(models[0].name, "gpt-4.1-mini");
        assert!(models.iter().all(|m| m.context_length.is_none()));
        assert!(models.iter().all(|m| m.pricing.is_none()));
    }

    #[test]
    fn model_catalog_tolerates_an_empty_list_and_rejects_non_json() {
        assert!(models_from_catalog(r#"{"object":"list"}"#)
            .expect("missing data is an empty catalog")
            .is_empty());
        let err = models_from_catalog("<html>bad gateway</html>").unwrap_err();
        assert!(matches!(err, AsyncError::Llm(_)));
    }

    #[test]
    fn from_config_applies_defaults() {
        std::env::set_var("EVER_ASYNC_TEST_OPENAI_DEFAULTS", "sk-unit-test");
        let provider = OpenAiProvider::from_config(&section(
            "api_key_env = \"EVER_ASYNC_TEST_OPENAI_DEFAULTS\"\n",
        ))
        .expect("defaults build");

        assert_eq!(provider.model, DEFAULT_MODEL);
        assert_eq!(provider.api_base, DEFAULT_API_BASE);
        assert_eq!(provider.max_tokens, DEFAULT_MAX_TOKENS);
        assert!(provider.organization.is_none());

        let info = provider.info();
        assert_eq!(info.id, "openai");
        assert_eq!(info.kind, PluginKind::Llm);
        assert_eq!(info.model.as_deref(), Some(DEFAULT_MODEL));
    }

    #[test]
    fn from_config_trims_the_api_base_and_clamps_max_tokens() {
        std::env::set_var("EVER_ASYNC_TEST_OPENAI_OVERRIDES", "sk-unit-test");
        let build = |max_tokens: i64| {
            OpenAiProvider::from_config(&section(&format!(
                "api_key_env = \"EVER_ASYNC_TEST_OPENAI_OVERRIDES\"\n\
                 model = \"gpt-4.1-mini\"\n\
                 api_base = \"https://ever.openai.azure.com/openai/deployments/async/\"\n\
                 organization = \"org-ever\"\n\
                 max_tokens = {max_tokens}\n"
            )))
            .expect("overrides build")
        };

        let provider = build(2048);
        assert_eq!(provider.model, "gpt-4.1-mini");
        // Trailing slash trimmed so `{api_base}/chat/completions` stays clean.
        assert_eq!(
            provider.api_base,
            "https://ever.openai.azure.com/openai/deployments/async"
        );
        assert_eq!(provider.organization.as_deref(), Some("org-ever"));
        assert_eq!(provider.max_tokens, 2048);

        assert_eq!(build(1).max_tokens, 64);
        assert_eq!(build(999_999).max_tokens, 4096);
    }

    #[test]
    fn from_config_requires_the_api_key_secret() {
        // No `api_key_env` key at all.
        let Err(err) = OpenAiProvider::from_config(&section("model = \"gpt-5\"\n")) else {
            panic!("a section without `api_key_env` must not build");
        };
        assert!(matches!(err, AsyncError::Config(_)), "{err}");

        // Named variable that is not set in the environment.
        let Err(err) = OpenAiProvider::from_config(&section(
            "api_key_env = \"EVER_ASYNC_TEST_OPENAI_ABSENT\"\n",
        )) else {
            panic!("an unset environment variable must not build");
        };
        let AsyncError::Config(message) = err else {
            panic!("expected a Config error");
        };
        assert!(message.contains("EVER_ASYNC_TEST_OPENAI_ABSENT"));
    }
}
