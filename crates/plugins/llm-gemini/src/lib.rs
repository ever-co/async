//! # ever-async-llm-gemini
//!
//! Google Gemini provider — classification and rewrite suggestions over the
//! Generative Language API.
//!
//! Gemini is **not** OpenAI-shaped, so none of the shared chat-completions
//! helpers apply: the system turn is a separate `systemInstruction`, message
//! text lives in `contents[].parts[].text`, the model name is part of the URL
//! path rather than the body, and decoding options sit under
//! `generationConfig`. This crate is therefore only that HTTP shape — every
//! prompt and every parse comes from `ever-async-llm-shared`, because one
//! wording across providers is the entire point of that crate.
//!
//! Malformed, blocked, and empty replies are errors, never guesses: the
//! pipeline reads an LLM error as "no opinion" and falls back to heuristics.

use std::time::Duration;

use ever_async_core::{
    async_trait, section_int, section_secret, section_str, AsyncError, Charter, Classification,
    ContextItem, InboundEvent, LlmProvider, ModelInfo, PluginInfo, PluginKind, PluginSection,
    Result,
};
use ever_async_llm_shared::{
    classify_system_prompt, classify_user_prompt, clean_rewrite, error_excerpt,
    parse_classification, rewrite_system_prompt, rewrite_user_prompt,
};
use serde::Deserialize;
use serde_json::{json, Value};

/// Classification is high-volume and low-difficulty, so the fast cheap model
/// is the right default.
const DEFAULT_MODEL: &str = "gemini-2.5-flash";
const DEFAULT_API_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";
const DEFAULT_MAX_TOKENS: u32 = 512;
/// Both jobs want the model's most predictable answer, not its most creative
/// one: a classifier must be reproducible and a rewrite must stay the
/// author's message.
const TEMPERATURE: f64 = 0.2;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// The API key travels in this header — never as a `?key=` query parameter,
/// which would leak the secret into proxy logs, request traces, and error
/// reports the moment anything goes wrong.
const API_KEY_HEADER: &str = "x-goog-api-key";
/// Generative Language method a model must support to answer a prompt;
/// embedding and legacy models advertise other methods only.
const GENERATE_CONTENT: &str = "generateContent";
/// Catalog ids are namespaced (`models/gemini-2.5-flash`); the request path
/// supplies the namespace itself, so it is stripped from stored ids.
const MODEL_PREFIX: &str = "models/";

/// [`LlmProvider`] backed by the Google Generative Language API.
pub struct GeminiProvider {
    client: reqwest::Client,
    api_key: String,
    model: String,
    api_base: String,
    max_tokens: u32,
}

impl GeminiProvider {
    /// Build from an `[llm.providers.gemini]` config section.
    ///
    /// Keys: `api_key_env` (required — names the env var holding the key),
    /// `model` (default `gemini-2.5-flash`, with or without the `models/`
    /// prefix), `api_base` (default
    /// `https://generativelanguage.googleapis.com/v1beta`), and `max_tokens`
    /// (default 512).
    pub fn from_config(section: &PluginSection) -> Result<Self> {
        let api_key = section_secret(section, "api_key")?;
        let model = section_str(section, "model").unwrap_or_else(|| DEFAULT_MODEL.to_string());
        // Accept a catalog id pasted back verbatim; the URL adds the prefix.
        let model = model
            .trim()
            .strip_prefix(MODEL_PREFIX)
            .unwrap_or(model.trim())
            .to_string();
        let api_base = section_str(section, "api_base")
            .unwrap_or_else(|| DEFAULT_API_BASE.to_string())
            .trim_end_matches('/')
            .to_string();
        // A negative or oversized cap falls back to the default rather than
        // failing startup — the provider is optional to the product.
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

    /// One system instruction plus one user turn against
    /// `POST /models/{model}:generateContent`; returns the candidate text.
    ///
    /// Error messages carry the status and a capped body excerpt — never the
    /// API key, which exists only in the request header.
    async fn complete(&self, system: &str, user: &str, json_mode: bool) -> Result<String> {
        let body = generate_content_body(system, user, self.max_tokens, json_mode);
        let url = format!(
            "{base}/{MODEL_PREFIX}{model}:{GENERATE_CONTENT}",
            base = self.api_base,
            model = self.model,
        );
        let response = self
            .client
            .post(url)
            .header(API_KEY_HEADER, &self.api_key)
            // `.json` sets `content-type: application/json`.
            .json(&body)
            .send()
            .await
            .map_err(|e| AsyncError::Llm(format!("gemini request failed: {e}")))?;

        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| AsyncError::Llm(format!("gemini response read failed: {e}")))?;
        if !status.is_success() {
            return Err(AsyncError::Llm(format!(
                "gemini returned {status}: {}",
                error_excerpt(&text)
            )));
        }
        extract_text(&text)
    }
}

#[async_trait]
impl LlmProvider for GeminiProvider {
    fn info(&self) -> PluginInfo {
        PluginInfo::new(
            "gemini",
            "Google Gemini",
            env!("CARGO_PKG_VERSION"),
            PluginKind::Llm,
        )
        .with_model(&self.model)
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
            "gemini classified message"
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

    /// The published catalog, filtered to models that can actually answer a
    /// prompt. Returns the API's first page only — it paginates, and the
    /// dashboard's picker wants a shortlist, not every embedding variant.
    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        let response = self
            .client
            .get(format!("{}/models", self.api_base))
            .header(API_KEY_HEADER, &self.api_key)
            .send()
            .await
            .map_err(|e| AsyncError::Llm(format!("gemini model list request failed: {e}")))?;

        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| AsyncError::Llm(format!("gemini model list read failed: {e}")))?;
        if !status.is_success() {
            return Err(AsyncError::Llm(format!(
                "gemini returned {status} for the model list: {}",
                error_excerpt(&text)
            )));
        }
        models_from_json(&text)
    }
}

/// Build a `generateContent` request body.
///
/// `json_mode` sets `responseMimeType: "application/json"`, which the
/// classifier's strict-JSON contract wants and a rewrite must never have — a
/// rewrite is prose the author posts verbatim.
fn generate_content_body(system: &str, user: &str, max_tokens: u32, json_mode: bool) -> Value {
    let mut generation_config = json!({
        "maxOutputTokens": max_tokens,
        "temperature": TEMPERATURE,
    });
    if json_mode {
        if let Some(object) = generation_config.as_object_mut() {
            object.insert("responseMimeType".to_string(), json!("application/json"));
        }
    }
    json!({
        "systemInstruction": { "parts": [{ "text": system }] },
        "contents": [{ "role": "user", "parts": [{ "text": user }] }],
        "generationConfig": generation_config,
    })
}

/// Concatenate `candidates[0].content.parts[*].text`.
///
/// A blocked prompt, a candidate-less reply, and a candidate carrying no text
/// are all errors rather than an empty string: an empty classification is
/// unparseable anyway, and an empty rewrite would be offered to the author as
/// a suggestion.
fn extract_text(raw: &str) -> Result<String> {
    let response: GenerateContentResponse = serde_json::from_str(raw)
        .map_err(|e| AsyncError::Llm(format!("gemini response parse failed: {e}")))?;

    // Checked before the candidate list: a block explains an empty list.
    if let Some(reason) = response.prompt_feedback.and_then(|f| f.block_reason) {
        return Err(AsyncError::Llm(format!(
            "gemini blocked the prompt (blockReason: {reason})"
        )));
    }
    let candidate = response.candidates.into_iter().next().ok_or_else(|| {
        AsyncError::Llm(format!(
            "gemini returned no candidates: {}",
            error_excerpt(raw)
        ))
    })?;
    let text: String = candidate
        .content
        .parts
        .iter()
        .filter_map(|part| part.text.as_deref())
        .collect();
    if text.trim().is_empty() {
        return Err(AsyncError::Llm(format!(
            "gemini candidate carried no text (finishReason: {})",
            candidate.finish_reason.as_deref().unwrap_or("unspecified"),
        )));
    }
    Ok(text)
}

/// Map the model catalog onto [`ModelInfo`], keeping only models that support
/// [`GENERATE_CONTENT`] and stripping the `models/` namespace from their ids.
fn models_from_json(raw: &str) -> Result<Vec<ModelInfo>> {
    let catalog: ModelCatalog = serde_json::from_str(raw)
        .map_err(|e| AsyncError::Llm(format!("gemini model list parse failed: {e}")))?;
    Ok(catalog
        .models
        .into_iter()
        .filter(|model| {
            model
                .supported_generation_methods
                .iter()
                .any(|method| method.as_str() == GENERATE_CONTENT)
        })
        .map(|model| {
            let id = model
                .name
                .strip_prefix(MODEL_PREFIX)
                .unwrap_or(&model.name)
                .to_string();
            ModelInfo {
                name: if model.display_name.is_empty() {
                    id.clone()
                } else {
                    model.display_name
                },
                id,
                context_length: model.input_token_limit,
                // The catalog publishes no prices.
                pricing: None,
            }
        })
        .collect())
}

/// Wire shape of a `generateContent` reply — only the fields we read.
#[derive(Deserialize)]
struct GenerateContentResponse {
    #[serde(default)]
    candidates: Vec<Candidate>,
    #[serde(default, rename = "promptFeedback")]
    prompt_feedback: Option<PromptFeedback>,
}

#[derive(Deserialize)]
struct Candidate {
    /// Absent when the candidate was stopped before producing content.
    #[serde(default)]
    content: Content,
    #[serde(default, rename = "finishReason")]
    finish_reason: Option<String>,
}

#[derive(Default, Deserialize)]
struct Content {
    #[serde(default)]
    parts: Vec<Part>,
}

#[derive(Deserialize)]
struct Part {
    /// Absent on non-text parts (inline data, function calls).
    #[serde(default)]
    text: Option<String>,
}

#[derive(Deserialize)]
struct PromptFeedback {
    #[serde(default, rename = "blockReason")]
    block_reason: Option<String>,
}

/// Wire shape of `GET /models`.
#[derive(Deserialize)]
struct ModelCatalog {
    #[serde(default)]
    models: Vec<CatalogModel>,
}

#[derive(Deserialize)]
struct CatalogModel {
    #[serde(default)]
    name: String,
    #[serde(default, rename = "displayName")]
    display_name: String,
    #[serde(default, rename = "inputTokenLimit")]
    input_token_limit: Option<u64>,
    #[serde(default, rename = "supportedGenerationMethods")]
    supported_generation_methods: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::toml;

    #[test]
    fn body_carries_the_system_instruction_user_turn_and_caps() {
        let body = generate_content_body("be terse", "hello", 256, false);
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "be terse");
        assert_eq!(body["contents"][0]["role"], "user");
        assert_eq!(body["contents"][0]["parts"][0]["text"], "hello");
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 256);
        assert_eq!(body["generationConfig"]["temperature"], 0.2);
        // Gemini takes the model in the URL path, never in the body.
        assert!(body.get("model").is_none());
    }

    #[test]
    fn only_the_classify_body_demands_json() {
        let classify = generate_content_body("system", "user", 512, true);
        assert_eq!(
            classify["generationConfig"]["responseMimeType"],
            "application/json"
        );

        // A rewrite is prose the author posts verbatim — JSON mode would
        // wrap it in a quoted string.
        let rewrite = generate_content_body("system", "user", 512, false);
        assert!(rewrite["generationConfig"]
            .get("responseMimeType")
            .is_none());
    }

    #[test]
    fn extract_text_concatenates_every_text_part_of_the_first_candidate() {
        let raw = r#"{
            "candidates": [
                { "content": { "role": "model", "parts": [
                    { "text": "{\"verdict\":" },
                    { "inlineData": { "mimeType": "image/png", "data": "zzz" } },
                    { "text": "\"clear\"}" }
                ] }, "finishReason": "STOP" },
                { "content": { "parts": [{ "text": "ignored" }] } }
            ]
        }"#;
        let text = extract_text(raw).expect("multi-part candidate reads");
        assert_eq!(text, r#"{"verdict":"clear"}"#);
    }

    #[test]
    fn a_blocked_prompt_is_an_error_naming_the_reason() {
        let raw = r#"{"candidates":[],"promptFeedback":{"blockReason":"SAFETY"}}"#;
        let AsyncError::Llm(message) = extract_text(raw).unwrap_err() else {
            panic!("expected an Llm error");
        };
        assert!(message.contains("blocked"), "message: {message}");
        assert!(message.contains("SAFETY"), "message: {message}");
    }

    #[test]
    fn a_reply_without_usable_candidates_is_an_error() {
        for raw in [
            r#"{}"#,
            r#"{"candidates":[]}"#,
            // Stopped on the token cap before emitting any text.
            r#"{"candidates":[{"content":{"parts":[]},"finishReason":"MAX_TOKENS"}]}"#,
            // Blocked at the candidate level: no content object at all.
            r#"{"candidates":[{"finishReason":"RECITATION"}]}"#,
            r#"not json at all"#,
        ] {
            let err = extract_text(raw).unwrap_err();
            assert!(matches!(err, AsyncError::Llm(_)), "raw: {raw}");
        }
    }

    #[test]
    fn extract_text_errors_never_carry_the_whole_body() {
        let raw = format!(r#"{{"candidates":[],"padding":"{}"}}"#, "x".repeat(5_000));
        let AsyncError::Llm(message) = extract_text(&raw).unwrap_err() else {
            panic!("expected an Llm error");
        };
        assert!(message.chars().count() < 400, "message: {message}");
    }

    #[test]
    fn model_list_keeps_chat_models_and_strips_the_namespace() {
        let raw = r#"{
            "models": [
                { "name": "models/gemini-2.5-flash", "displayName": "Gemini 2.5 Flash",
                  "inputTokenLimit": 1048576,
                  "supportedGenerationMethods": ["generateContent", "countTokens"] },
                { "name": "models/text-embedding-004", "displayName": "Text Embedding 004",
                  "inputTokenLimit": 2048,
                  "supportedGenerationMethods": ["embedContent"] },
                { "name": "models/gemini-1.0-pro", "supportedGenerationMethods": ["generateMessage"] },
                { "name": "gemini-2.5-pro", "supportedGenerationMethods": ["generateContent"] }
            ]
        }"#;
        let models = models_from_json(raw).expect("catalog parses");

        assert_eq!(models.len(), 2, "only generateContent models survive");
        assert_eq!(models[0].id, "gemini-2.5-flash");
        assert_eq!(models[0].name, "Gemini 2.5 Flash");
        assert_eq!(models[0].context_length, Some(1_048_576));
        assert!(models[0].pricing.is_none());
        // An unprefixed name is left alone, and a missing label falls back
        // to the id so the picker never renders a blank row.
        assert_eq!(models[1].id, "gemini-2.5-pro");
        assert_eq!(models[1].name, "gemini-2.5-pro");
        assert!(models[1].context_length.is_none());
    }

    #[test]
    fn an_unparseable_model_list_is_an_error() {
        let err = models_from_json("<html>502 Bad Gateway</html>").unwrap_err();
        assert!(matches!(err, AsyncError::Llm(_)));
    }

    #[test]
    fn from_config_applies_defaults_and_normalizes_the_model_id() {
        std::env::set_var("EVER_ASYNC_GEMINI_TEST_KEY", "not-a-real-key");
        let section: PluginSection = toml::from_str(
            r#"
            api_key_env = "EVER_ASYNC_GEMINI_TEST_KEY"
            "#,
        )
        .expect("section parses");
        let provider = GeminiProvider::from_config(&section).expect("defaults build");
        assert_eq!(provider.model, DEFAULT_MODEL);
        assert_eq!(provider.api_base, DEFAULT_API_BASE);
        assert_eq!(provider.max_tokens, DEFAULT_MAX_TOKENS);
        let info = provider.info();
        assert_eq!(info.id, "gemini");
        assert_eq!(info.model.as_deref(), Some(DEFAULT_MODEL));

        let section: PluginSection = toml::from_str(
            r#"
            api_key_env = "EVER_ASYNC_GEMINI_TEST_KEY"
            model = "models/gemini-2.5-pro"
            api_base = "https://gateway.internal/v1beta/"
            max_tokens = 2048
            "#,
        )
        .expect("section parses");
        let provider = GeminiProvider::from_config(&section).expect("overrides build");
        // The `models/` namespace belongs to the URL, not to the stored id.
        assert_eq!(provider.model, "gemini-2.5-pro");
        assert_eq!(provider.api_base, "https://gateway.internal/v1beta");
        assert_eq!(provider.max_tokens, 2048);
    }

    #[test]
    fn a_nonsense_token_cap_falls_back_to_the_default() {
        std::env::set_var("EVER_ASYNC_GEMINI_TEST_KEY_CAP", "not-a-real-key");
        let section: PluginSection = toml::from_str(
            r#"
            api_key_env = "EVER_ASYNC_GEMINI_TEST_KEY_CAP"
            max_tokens = -1
            "#,
        )
        .expect("section parses");
        let provider = GeminiProvider::from_config(&section).expect("provider builds");
        assert_eq!(provider.max_tokens, DEFAULT_MAX_TOKENS);
    }
}
