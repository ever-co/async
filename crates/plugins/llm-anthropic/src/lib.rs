//! Anthropic LLM provider — classifies the ambiguous middle and suggests
//! message rewrites via the Claude Messages API.
//!
//! The provider is deliberately narrow: it owns the Anthropic-native HTTP
//! shape (`POST /v1/messages`, `x-api-key` + `anthropic-version`) and nothing
//! else. Prompts, strict-JSON parsing and rewrite cleanup come from
//! `ever-async-llm-shared`, so Claude is asked exactly what every other
//! provider is asked — a verdict must not depend on which vendor answered.
//!
//! Malformed replies are errors, never guesses: the pipeline reads an LLM
//! error as "no opinion" and falls back to heuristics.
//!
//! ```toml
//! [llm]
//! provider = "anthropic"
//!
//! [llm.providers.anthropic]
//! api_key_env = "ANTHROPIC_API_KEY"
//! model = "claude-haiku-4-5-20251001"
//! max_tokens = 512
//! ```

use std::time::Duration;

use ever_async_core::{
    async_trait, section_secret, section_str, AsyncError, Charter, Classification, ContextItem,
    InboundEvent, LlmProvider, ModelInfo, PluginInfo, PluginKind, PluginSection, Result,
};
use ever_async_llm_shared::{
    classify_system_prompt, classify_user_prompt, clean_rewrite, error_excerpt,
    parse_classification, rewrite_system_prompt, rewrite_user_prompt,
};
use serde::Deserialize;

const DEFAULT_MODEL: &str = "claude-haiku-4-5-20251001";
const DEFAULT_API_BASE: &str = "https://api.anthropic.com";
const DEFAULT_MAX_TOKENS: u32 = 512;
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Models the dashboard offers for this provider. Anthropic publishes no
/// catalog endpoint on the Messages API, so the current family is static and
/// travels with the crate version.
const CLAUDE_FAMILY: &[(&str, &str)] = &[
    ("claude-fable-5", "Claude Fable 5"),
    ("claude-opus-5", "Claude Opus 5"),
    ("claude-sonnet-5", "Claude Sonnet 5"),
    ("claude-haiku-4-5-20251001", "Claude Haiku 4.5"),
];

/// [`LlmProvider`] backed by the Anthropic Messages API.
pub struct AnthropicProvider {
    client: reqwest::Client,
    api_key: String,
    model: String,
    api_base: String,
    max_tokens: u32,
}

impl AnthropicProvider {
    /// Build from the `[llm.providers.anthropic]` config section.
    ///
    /// Keys: `api_key_env` (required — names the env var holding the key),
    /// `model` (default `claude-haiku-4-5-20251001`; classification is
    /// high-volume/low-difficulty, so the fast cheap model is the right
    /// default), `api_base` (default `https://api.anthropic.com`), and
    /// `max_tokens` (default 512).
    pub fn from_config(section: &PluginSection) -> Result<Self> {
        let api_key = section_secret(section, "api_key")?;
        let model = section_str(section, "model").unwrap_or_else(|| DEFAULT_MODEL.to_string());
        let api_base = section_str(section, "api_base")
            .unwrap_or_else(|| DEFAULT_API_BASE.to_string())
            .trim_end_matches('/')
            .to_string();
        let max_tokens = section
            .get("max_tokens")
            .and_then(|v| v.as_integer())
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(DEFAULT_MAX_TOKENS);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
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

    /// One system + one user turn against `POST /v1/messages`; returns the
    /// first content block's text. Anthropic takes the system prompt as a
    /// top-level field rather than a message, which is why this provider keeps
    /// its own request shape instead of the shared chat-completions body.
    /// Error messages carry the status and a body excerpt — never the API key.
    async fn complete(&self, system: &str, user_content: &str) -> Result<String> {
        let body = serde_json::json!({
            "model": self.model,
            "max_tokens": self.max_tokens,
            "system": system,
            "messages": [{ "role": "user", "content": user_content }],
        });
        let response = self
            .client
            .post(format!("{}/v1/messages", self.api_base))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", ANTHROPIC_VERSION)
            // `.json` sets `content-type: application/json`.
            .json(&body)
            .send()
            .await
            .map_err(|e| AsyncError::Llm(format!("anthropic request failed: {e}")))?;

        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| AsyncError::Llm(format!("anthropic response read failed: {e}")))?;
        if !status.is_success() {
            return Err(AsyncError::Llm(format!(
                "anthropic returned {status}: {}",
                error_excerpt(&text)
            )));
        }
        let parsed: MessagesResponse = serde_json::from_str(&text)
            .map_err(|e| AsyncError::Llm(format!("anthropic response parse failed: {e}")))?;
        parsed
            .content
            .into_iter()
            .next()
            .map(|block| block.text)
            .ok_or_else(|| AsyncError::Llm("anthropic response had no content blocks".to_string()))
    }
}

#[async_trait]
impl LlmProvider for AnthropicProvider {
    fn info(&self) -> PluginInfo {
        PluginInfo::new(
            "anthropic",
            "Anthropic Claude",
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
            )
            .await?;
        let classification = parse_classification(&reply)?;
        tracing::debug!(
            verdict = ?classification.verdict,
            confidence = classification.confidence,
            "anthropic classified message"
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
            )
            .await?;
        Ok(clean_rewrite(&reply))
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        Ok(claude_family())
    }
}

/// The Claude models this provider is meant to be pointed at, newest family
/// first. Context windows and pricing are omitted rather than guessed — the
/// dashboard renders those fields only when a provider publishes them.
fn claude_family() -> Vec<ModelInfo> {
    CLAUDE_FAMILY
        .iter()
        .map(|(id, name)| ModelInfo {
            id: (*id).to_string(),
            name: (*name).to_string(),
            context_length: None,
            pricing: None,
        })
        .collect()
}

/// Wire shape of a Messages API success response — only what we read.
#[derive(Deserialize)]
struct MessagesResponse {
    #[serde(default)]
    content: Vec<ContentBlock>,
}

#[derive(Deserialize)]
struct ContentBlock {
    #[serde(default)]
    text: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::{toml, Missing, Verdict};

    /// Env var is unique to this crate's tests so a parallel crate cannot race it.
    const TEST_KEY_VAR: &str = "EVER_ASYNC_ANTHROPIC_TEST_KEY";

    fn section(toml_src: &str) -> PluginSection {
        toml::from_str(toml_src).expect("test section parses")
    }

    fn provider(extra: &str) -> AnthropicProvider {
        std::env::set_var(TEST_KEY_VAR, "sk-ant-test");
        let src = format!("api_key_env = \"{TEST_KEY_VAR}\"\n{extra}");
        AnthropicProvider::from_config(&section(&src)).expect("section builds")
    }

    #[test]
    fn defaults_to_the_fast_model_and_the_public_api_base() {
        let p = provider("");
        assert_eq!(p.model, DEFAULT_MODEL);
        assert_eq!(p.api_base, DEFAULT_API_BASE);
        assert_eq!(p.max_tokens, DEFAULT_MAX_TOKENS);
    }

    #[test]
    fn info_reports_the_configured_model_to_the_dashboard() {
        let p = provider("model = \"claude-sonnet-5\"\n");
        let info = p.info();
        assert_eq!(info.id, "anthropic");
        assert_eq!(info.name, "Anthropic Claude");
        assert_eq!(info.kind, PluginKind::Llm);
        assert_eq!(info.model.as_deref(), Some("claude-sonnet-5"));
    }

    #[test]
    fn a_missing_key_variable_is_a_config_error() {
        // `unwrap_err` would demand `Debug` on the provider, and a derived
        // `Debug` would print the resolved API key.
        let err = match AnthropicProvider::from_config(&section(
            "api_key_env = \"EVER_ASYNC_ANTHROPIC_UNSET_VAR\"",
        )) {
            Ok(_) => panic!("an unset key variable must be rejected"),
            Err(e) => e,
        };
        assert!(matches!(err, AsyncError::Config(_)));
    }

    #[test]
    fn list_models_offers_the_current_claude_family() {
        let ids: Vec<String> = claude_family().into_iter().map(|m| m.id).collect();
        assert_eq!(
            ids,
            vec![
                "claude-fable-5",
                "claude-opus-5",
                "claude-sonnet-5",
                "claude-haiku-4-5-20251001",
            ]
        );
        // Every entry carries a human label; none invents a context window.
        assert!(claude_family()
            .iter()
            .all(|m| !m.name.is_empty() && m.context_length.is_none()));
        // The default model must be one the picker offers.
        assert!(ids.iter().any(|id| id == DEFAULT_MODEL));
    }

    /// Reply parsing now lives in `ever-async-llm-shared`; these cases guard
    /// the wiring — a fenced, prose-wrapped or malformed Claude reply must be
    /// handled the same way here as for every other provider.
    #[test]
    fn classifier_replies_are_parsed_by_the_shared_parser() {
        let clear = parse_classification(r#"{"verdict":"clear","confidence":0.92}"#)
            .expect("clear reply parses");
        assert_eq!(clear.verdict, Verdict::Clear);

        let fenced = concat!(
            "```json\n",
            "{\"verdict\":\"low_context\",\"confidence\":0.8,",
            "\"missing\":[\"link\",\"telepathy\"],",
            "\"reasons\":[\"No link to the PR.\"]}\n",
            "```",
        );
        let c = parse_classification(fenced).expect("fenced reply parses");
        assert_eq!(c.verdict, Verdict::LowContext);
        // "telepathy" is unknown and must be ignored, not guessed at.
        assert_eq!(c.missing.len(), 1);
        assert!(matches!(c.missing[0], Missing::Link { .. }));
        assert_eq!(c.reasons, vec!["No link to the PR.".to_string()]);

        let err = parse_classification("The message looks fine to me!").unwrap_err();
        assert!(matches!(err, AsyncError::Llm(_)));
    }

    #[test]
    fn rewrite_replies_are_cleaned_by_the_shared_cleaner() {
        assert_eq!(
            clean_rewrite("Here's the rewritten message:\n```\nShip it by Friday.\n```"),
            "Ship it by Friday."
        );
    }
}
