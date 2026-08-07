//! # ever-async-llm-compat
//!
//! The generic OpenAI-compatible provider: one crate for every endpoint that
//! speaks `POST {api_base}/chat/completions` and that Ever Async does not ship
//! a dedicated plugin for — Groq, DeepSeek, Mistral, Together, Fireworks,
//! Perplexity, vLLM, LM Studio, LiteLLM proxies, Azure OpenAI.
//!
//! Two decisions make it generic rather than merely configurable:
//!
//! - **The registry id is configurable.** A team pointing this crate at Groq
//!   registers it as `groq`, so `/async status` and the dashboard name the
//!   vendor instead of a placeholder. Ids are lowercase `[a-z0-9-]{1,32}`.
//! - **Nothing about the endpoint is assumed.** `api_base` and `model` are
//!   required — there is no sane default across ten vendors; the API key is
//!   optional (vLLM and LM Studio take none); JSON mode is switchable off
//!   (some endpoints reject `response_format`); and extra headers pass through
//!   verbatim (Azure's `api-key`, a proxy's own token).
//!
//! Prompts and reply parsing come from `ever-async-llm-shared`, so this
//! provider judges messages exactly like the dedicated ones do.
//!
//! ## Groq
//!
//! ```toml
//! [llm]
//! provider = "groq"
//!
//! [llm.providers.groq]
//! id = "groq"
//! api_base = "https://api.groq.com/openai/v1"
//! api_key_env = "GROQ_API_KEY"
//! model = "llama-3.3-70b-versatile"
//! ```
//!
//! ## DeepSeek
//!
//! ```toml
//! [llm]
//! provider = "deepseek"
//! fallback = ["vllm"]
//!
//! [llm.providers.deepseek]
//! id = "deepseek"
//! display_name = "DeepSeek"
//! api_base = "https://api.deepseek.com/v1"
//! api_key_env = "DEEPSEEK_API_KEY"
//! model = "deepseek-chat"
//! max_tokens = 512
//! ```
//!
//! ## Local vLLM (no credentials, no JSON mode)
//!
//! ```toml
//! [llm.providers.vllm]
//! id = "vllm"
//! display_name = "vLLM (local)"
//! api_base = "http://192.168.1.50:8000/v1"
//! model = "Qwen/Qwen3-8B"
//! # Older builds reject `response_format`; the classifier parser tolerates
//! # fenced and prose-wrapped JSON, so turning it off stays safe.
//! json_mode = false
//! ```
//!
//! ## Azure OpenAI (deployment URL, `api-key` header, pinned api-version)
//!
//! A query string on `api_base` is preserved — Azure requires `api-version`
//! to survive onto every request.
//!
//! ```toml
//! [llm.providers.azure]
//! id = "azure-openai"
//! api_base = "https://ACCOUNT.openai.azure.com/openai/deployments/DEPLOYMENT?api-version=2024-10-21"
//! model = "gpt-4o-mini"
//!
//! [llm.providers.azure.headers]
//! "api-key" = "..."
//! ```
//!
//! Header values are read from the config file verbatim, so prefer
//! `api_key_env` (sent as `Authorization: Bearer …`) wherever the endpoint
//! accepts it — that path keeps the credential in the environment.

use std::collections::HashMap;
use std::time::Duration;

use ever_async_core::{
    async_trait, section_bool, section_int, section_map, section_secret_opt, section_str,
    AsyncError, Charter, Classification, ContextItem, InboundEvent, LlmProvider, ModelInfo,
    PluginInfo, PluginKind, PluginSection, Result,
};
use ever_async_llm_shared::{
    chat_body, classify_system_prompt, classify_user_prompt, clean_rewrite, error_excerpt,
    extract_chat_text, parse_classification, rewrite_system_prompt, rewrite_user_prompt,
};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::StatusCode;
use serde::Deserialize;

/// Registry id when the operator names none. Deliberately vendor-neutral: a
/// team that points this crate at one vendor should set `id` to that vendor.
const DEFAULT_ID: &str = "openai-compat";
/// Ids are short enough to read in a Slack status line and in a metric label.
const MAX_ID_LEN: usize = 32;
const DEFAULT_MAX_TOKENS: u32 = 512;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Endpoints this provider is meant for, quoted in the `api_base` error so a
/// first-time operator does not have to leave the terminal to fix it.
const API_BASE_EXAMPLES: &str = "https://api.groq.com/openai/v1 (Groq), \
     https://api.deepseek.com/v1 (DeepSeek), https://api.mistral.ai/v1 (Mistral), \
     https://api.together.xyz/v1 (Together), or http://localhost:8000/v1 (vLLM / LM Studio)";

/// [`LlmProvider`] for any endpoint that speaks OpenAI chat-completions.
pub struct CompatProvider {
    client: reqwest::Client,
    /// Registry id — operator-chosen, so the fleet can run two compat
    /// providers (say `groq` and `vllm`) side by side in one fallback chain.
    id: String,
    display_name: String,
    /// Endpoint root, trailing slash removed; may carry a query string.
    api_base: String,
    api_key: Option<String>,
    model: String,
    max_tokens: u32,
    /// Off for endpoints that reject `response_format`; classification only —
    /// a rewrite is prose and never asks for JSON.
    json_mode: bool,
    extra_headers: HeaderMap,
}

impl CompatProvider {
    /// Build from an `[llm.providers.<id>]` section.
    ///
    /// Required: `api_base` (endpoint root, e.g. `https://api.groq.com/openai/v1`)
    /// and `model` — no default is honest across ten vendors.
    /// Optional: `id` (default `openai-compat`, lowercase `[a-z0-9-]{1,32}`),
    /// `display_name` (default derived from `id`), `api_key_env` (omit for
    /// local servers), `max_tokens` (default 512), `json_mode` (default true),
    /// and a `[<section>.headers]` table sent verbatim on every request.
    pub fn from_config(section: &PluginSection) -> Result<Self> {
        let id = section_str(section, "id").unwrap_or_else(|| DEFAULT_ID.to_string());
        if !is_valid_id(&id) {
            return Err(AsyncError::Config(format!(
                "`id` must be lowercase [a-z0-9-], 1..={MAX_ID_LEN} characters (got `{id}`)"
            )));
        }
        let display_name =
            section_str(section, "display_name").unwrap_or_else(|| derive_display_name(&id));

        let api_base = section_str(section, "api_base")
            .map(|base| base.trim().trim_end_matches('/').to_string())
            .filter(|base| base.starts_with("http://") || base.starts_with("https://"))
            .ok_or_else(|| {
                AsyncError::Config(format!(
                    "`api_base` is required and must be an absolute http(s) endpoint root — \
                     e.g. {API_BASE_EXAMPLES}"
                ))
            })?;

        let model = section_str(section, "model").ok_or_else(|| {
            AsyncError::Config(
                "`model` is required — OpenAI-compatible endpoints share no model name \
                 (e.g. `llama-3.3-70b-versatile` on Groq, `deepseek-chat` on DeepSeek)"
                    .to_string(),
            )
        })?;

        // Absent is the default; present but nonsensical is a config error, not
        // a silent fallback — a zero token budget yields an empty reply.
        let max_tokens = match section_int(section, "max_tokens") {
            None => DEFAULT_MAX_TOKENS,
            Some(raw) => u32::try_from(raw)
                .ok()
                .filter(|value| *value > 0)
                .ok_or_else(|| {
                    AsyncError::Config(format!(
                        "`max_tokens` must be a positive integer (got {raw})"
                    ))
                })?,
        };

        let api_key = section_secret_opt(section, "api_key")?;
        let json_mode = section_bool(section, "json_mode").unwrap_or(true);
        let extra_headers = build_headers(&section_map(section, "headers"))?;

        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|e| AsyncError::Http(format!("build http client: {e}")))?;

        Ok(Self {
            client,
            id,
            display_name,
            api_base,
            api_key,
            model,
            max_tokens,
            json_mode,
            extra_headers,
        })
    }

    /// Bearer auth first, then the operator's headers — so a `headers` entry
    /// can replace `Authorization` for gateways that expect their own scheme.
    fn authorized(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let request = match &self.api_key {
            Some(key) => request.bearer_auth(key),
            None => request,
        };
        request.headers(self.extra_headers.clone())
    }

    /// One system + one user turn against `POST {api_base}/chat/completions`.
    /// Errors carry the status and a body excerpt — never a credential.
    async fn complete(&self, system: &str, user: &str, json_mode: bool) -> Result<String> {
        let body = chat_body(&self.model, system, user, self.max_tokens, json_mode);
        let request = self
            .client
            .post(endpoint(&self.api_base, "chat/completions"))
            // `.json` sets `content-type: application/json`.
            .json(&body);
        let response = self
            .authorized(request)
            .send()
            .await
            .map_err(|e| AsyncError::Llm(format!("{} request failed: {e}", self.id)))?;

        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| AsyncError::Llm(format!("{} response read failed: {e}", self.id)))?;
        if !status.is_success() {
            return Err(AsyncError::Llm(format!(
                "{} returned {status}: {}",
                self.id,
                error_excerpt(&text)
            )));
        }
        let parsed: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| AsyncError::Llm(format!("{} response was not JSON: {e}", self.id)))?;
        extract_chat_text(&parsed)
    }
}

#[async_trait]
impl LlmProvider for CompatProvider {
    fn info(&self) -> PluginInfo {
        PluginInfo::new(
            &self.id,
            &self.display_name,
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
                self.json_mode,
            )
            .await?;
        let classification = parse_classification(&reply)?;
        tracing::debug!(
            provider = %self.id,
            verdict = ?classification.verdict,
            confidence = classification.confidence,
            "compat provider classified message"
        );
        Ok(classification)
    }

    async fn suggest_rewrite(
        &self,
        event: &InboundEvent,
        context: &[ContextItem],
        charter: &Charter,
    ) -> Result<String> {
        // A rewrite is prose: JSON mode would corrupt it whatever the config says.
        let reply = self
            .complete(
                &rewrite_system_prompt(charter),
                &rewrite_user_prompt(event, context),
                false,
            )
            .await?;
        Ok(clean_rewrite(&reply))
    }

    /// `GET {api_base}/models`. A 404 is an answer, not a failure — vLLM
    /// builds, LM Studio and most proxies simply do not implement the catalog,
    /// and the dashboard's model picker must not break because of it.
    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        let request = self.client.get(endpoint(&self.api_base, "models"));
        let response = self
            .authorized(request)
            .send()
            .await
            .map_err(|e| AsyncError::Llm(format!("{} model list failed: {e}", self.id)))?;

        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            tracing::debug!(provider = %self.id, "endpoint does not publish a model catalog");
            return Ok(Vec::new());
        }
        let text = response
            .text()
            .await
            .map_err(|e| AsyncError::Llm(format!("{} model list read failed: {e}", self.id)))?;
        if !status.is_success() {
            return Err(AsyncError::Llm(format!(
                "{} model list returned {status}: {}",
                self.id,
                error_excerpt(&text)
            )));
        }
        parse_models(&text)
    }
}

/// One entry of `GET /models`, in either published shape. Only the fields the
/// dashboard shows are read; vendors add many more.
#[derive(Deserialize)]
struct ModelEntry {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    context_length: Option<u64>,
}

/// Read a model catalog into [`ModelInfo`]s.
///
/// Accepts both published shapes — `{"data":[…]}` (OpenAI, Groq, DeepSeek) and
/// a bare array (some proxies) — and errors on anything else rather than
/// reporting an empty catalog that would look like a working endpoint with no
/// models.
fn parse_models(raw: &str) -> Result<Vec<ModelInfo>> {
    let value: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| AsyncError::Llm(format!("model list was not JSON: {e}")))?;
    let array = match value.get("data") {
        Some(data) if data.is_array() => data,
        _ if value.is_array() => &value,
        _ => {
            return Err(AsyncError::Llm(format!(
                "model list had neither a `data` array nor a top-level array: {}",
                error_excerpt(raw)
            )))
        }
    };
    let entries: Vec<ModelEntry> = serde_json::from_value(array.clone())
        .map_err(|e| AsyncError::Llm(format!("model list entries were unreadable: {e}")))?;
    Ok(entries
        .into_iter()
        .map(|entry| ModelInfo {
            name: entry.name.unwrap_or_else(|| entry.id.clone()),
            id: entry.id,
            context_length: entry.context_length,
            pricing: None,
        })
        .collect())
}

/// Join `path` onto an endpoint root, preserving a query string the root
/// carries — Azure OpenAI pins `?api-version=`, which must stay on the URL.
fn endpoint(api_base: &str, path: &str) -> String {
    match api_base.split_once('?') {
        Some((base, query)) => format!("{}/{path}?{query}", base.trim_end_matches('/')),
        None => format!("{api_base}/{path}"),
    }
}

/// `[a-z0-9-]{1,32}` — the id becomes a metric label and a dashboard key, so
/// it stays in the same shape as every built-in plugin id.
fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Human label for an id the operator did not name: the generic default keeps
/// the generic label, a vendor id is title-cased ("deepseek" → "Deepseek").
fn derive_display_name(id: &str) -> String {
    if id == DEFAULT_ID {
        return "OpenAI-compatible".to_string();
    }
    let titled = id
        .split('-')
        .filter(|segment| !segment.is_empty())
        .map(|segment| {
            let mut chars = segment.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    if titled.is_empty() {
        id.to_string()
    } else {
        titled
    }
}

/// Validate the `headers` table once, at startup, so a typo is a config error
/// instead of a per-request failure. Values are marked sensitive and are never
/// echoed into an error — one of them may be a credential.
fn build_headers(raw: &HashMap<String, String>) -> Result<HeaderMap> {
    let mut headers = HeaderMap::with_capacity(raw.len());
    for (key, value) in raw {
        let name = HeaderName::from_bytes(key.as_bytes()).map_err(|_| {
            AsyncError::Config(format!("`headers` key `{key}` is not a valid header name"))
        })?;
        let mut value = HeaderValue::from_str(value).map_err(|_| {
            AsyncError::Config(format!(
                "value of header `{name}` is not a valid header value"
            ))
        })?;
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::toml;

    fn section(toml_src: &str) -> PluginSection {
        toml::from_str(toml_src).expect("test section parses")
    }

    fn groq_section() -> PluginSection {
        section(
            r#"
            id = "groq"
            api_base = "https://api.groq.com/openai/v1/"
            model = "llama-3.3-70b-versatile"
            "#,
        )
    }

    /// `unwrap_err` would demand `Debug` on the provider, and a derived
    /// `Debug` would print the resolved API key. Reject the section instead.
    fn rejects(section: &PluginSection) -> AsyncError {
        match CompatProvider::from_config(section) {
            Ok(_) => panic!("expected the section to be rejected"),
            Err(e) => e,
        }
    }

    #[test]
    fn builds_from_a_minimal_local_section() {
        let provider = CompatProvider::from_config(&section(
            r#"
            api_base = "http://localhost:8000/v1"
            model = "Qwen/Qwen3-8B"
            "#,
        ))
        .expect("api_base + model is enough");
        let info = provider.info();
        assert_eq!(info.id, DEFAULT_ID);
        assert_eq!(info.name, "OpenAI-compatible");
        assert_eq!(info.model.as_deref(), Some("Qwen/Qwen3-8B"));
        assert_eq!(info.kind, PluginKind::Llm);
        // A local endpoint needs no credential and defaults to JSON mode.
        assert!(provider.api_key.is_none());
        assert!(provider.json_mode);
        assert_eq!(provider.max_tokens, DEFAULT_MAX_TOKENS);
    }

    #[test]
    fn id_and_display_name_reach_the_dashboard() {
        let provider = CompatProvider::from_config(&groq_section()).expect("groq section builds");
        let info = provider.info();
        assert_eq!(info.id, "groq");
        assert_eq!(info.name, "Groq");

        let named = CompatProvider::from_config(&section(
            r#"
            id = "vllm"
            display_name = "vLLM (local)"
            api_base = "http://localhost:8000/v1"
            model = "m"
            "#,
        ))
        .expect("explicit display name builds");
        assert_eq!(named.info().name, "vLLM (local)");
    }

    #[test]
    fn missing_api_base_and_model_are_config_errors() {
        let no_base = rejects(&section("model = \"m\""));
        assert!(matches!(no_base, AsyncError::Config(ref m) if m.contains("api.groq.com")));

        let no_model = rejects(&section("api_base = \"https://x.test/v1\""));
        assert!(matches!(no_model, AsyncError::Config(ref m) if m.contains("`model` is required")));

        let relative = rejects(&section(
            r#"
            api_base = "api.groq.com/openai/v1"
            model = "m"
            "#,
        ));
        assert!(matches!(relative, AsyncError::Config(_)));
    }

    #[test]
    fn ids_outside_the_allowed_shape_are_rejected() {
        for bad in ["Groq", "my provider", "gro_q", "", &"g".repeat(33)] {
            let src = format!("id = \"{bad}\"\napi_base = \"https://x.test/v1\"\nmodel = \"m\"\n");
            let err = rejects(&section(&src));
            assert!(matches!(err, AsyncError::Config(_)), "id: {bad}");
        }
        for good in ["groq", "deepseek", "azure-openai", "vllm2"] {
            assert!(is_valid_id(good), "id: {good}");
        }
    }

    #[test]
    fn max_tokens_must_be_a_positive_integer() {
        for bad in ["0", "-1", "9999999999"] {
            let src =
                format!("api_base = \"https://x.test/v1\"\nmodel = \"m\"\nmax_tokens = {bad}\n");
            let err = rejects(&section(&src));
            assert!(matches!(err, AsyncError::Config(_)), "max_tokens: {bad}");
        }
        let ok = CompatProvider::from_config(&section(
            "api_base = \"https://x.test/v1\"\nmodel = \"m\"\nmax_tokens = 1024\n",
        ))
        .expect("positive max_tokens builds");
        assert_eq!(ok.max_tokens, 1024);
    }

    #[test]
    fn json_mode_can_be_switched_off() {
        let provider = CompatProvider::from_config(&section(
            r#"
            api_base = "http://localhost:1234/v1"
            model = "m"
            json_mode = false
            "#,
        ))
        .expect("json_mode = false builds");
        assert!(!provider.json_mode);
    }

    #[test]
    fn api_key_comes_from_the_environment_only() {
        // A section without `api_key_env` must build: local endpoints take none.
        let anonymous = CompatProvider::from_config(&groq_section()).expect("no key is fine");
        assert!(anonymous.api_key.is_none());

        // A named variable that is not set is a config error, never a silent
        // anonymous request. The variable name is unique to this test so a
        // parallel test cannot race it.
        let src = "api_base = \"https://x.test/v1\"\nmodel = \"m\"\n\
                   api_key_env = \"EVER_ASYNC_COMPAT_TEST_KEY\"\n";
        let err = rejects(&section(src));
        assert!(matches!(err, AsyncError::Config(_)));

        std::env::set_var("EVER_ASYNC_COMPAT_TEST_KEY", "sk-test");
        let provider = CompatProvider::from_config(&section(src)).expect("set variable resolves");
        assert!(provider.api_key.is_some());
        std::env::remove_var("EVER_ASYNC_COMPAT_TEST_KEY");
    }

    #[test]
    fn extra_headers_are_validated_at_startup() {
        let provider = CompatProvider::from_config(&section(
            r#"
            id = "azure-openai"
            api_base = "https://acct.openai.azure.com/openai/deployments/d?api-version=2024-10-21"
            model = "gpt-4o-mini"

            [headers]
            "api-key" = "secret-value"
            "#,
        ))
        .expect("header table builds");
        assert_eq!(provider.extra_headers.len(), 1);
        assert!(provider.extra_headers.contains_key("api-key"));
        // The value is marked sensitive so debug output cannot leak it.
        let value = provider
            .extra_headers
            .get("api-key")
            .expect("header present");
        assert!(value.is_sensitive());

        let bad = build_headers(&HashMap::from([(
            "bad header".to_string(),
            "v".to_string(),
        )]))
        .unwrap_err();
        assert!(matches!(bad, AsyncError::Config(_)));
    }

    #[test]
    fn endpoint_preserves_a_pinned_query_string() {
        assert_eq!(
            endpoint("https://api.groq.com/openai/v1", "chat/completions"),
            "https://api.groq.com/openai/v1/chat/completions"
        );
        assert_eq!(
            endpoint(
                "https://acct.openai.azure.com/openai/deployments/d?api-version=2024-10-21",
                "chat/completions"
            ),
            "https://acct.openai.azure.com/openai/deployments/d/chat/completions\
             ?api-version=2024-10-21"
        );
        assert_eq!(
            endpoint("http://localhost:8000/v1", "models"),
            "http://localhost:8000/v1/models"
        );
    }

    #[test]
    fn parses_both_published_model_catalog_shapes() {
        let wrapped = parse_models(
            r#"{"object":"list","data":[
                 {"id":"llama-3.3-70b-versatile","context_length":131072},
                 {"id":"deepseek-chat","name":"DeepSeek Chat"}
               ]}"#,
        )
        .expect("`data` catalog parses");
        assert_eq!(wrapped.len(), 2);
        assert_eq!(wrapped[0].id, "llama-3.3-70b-versatile");
        // A vendor that publishes no label falls back to the id.
        assert_eq!(wrapped[0].name, "llama-3.3-70b-versatile");
        assert_eq!(wrapped[0].context_length, Some(131_072));
        assert_eq!(wrapped[1].name, "DeepSeek Chat");
        assert!(wrapped[1].context_length.is_none());

        let bare = parse_models(r#"[{"id":"local-model"}]"#).expect("bare array parses");
        assert_eq!(bare.len(), 1);
        assert_eq!(bare[0].name, "local-model");

        let empty = parse_models(r#"{"data":[]}"#).expect("empty catalog parses");
        assert!(empty.is_empty());
    }

    #[test]
    fn unreadable_model_catalogs_are_errors_not_empty_lists() {
        for raw in [
            "<html>404</html>",
            r#"{"error":"not implemented"}"#,
            r#"{"data":[{"name":"no id"}]}"#,
        ] {
            let err = parse_models(raw).unwrap_err();
            assert!(matches!(err, AsyncError::Llm(_)), "raw: {raw}");
        }
    }

    #[test]
    fn display_names_are_derived_only_from_the_id() {
        assert_eq!(derive_display_name("groq"), "Groq");
        assert_eq!(derive_display_name("deepseek"), "Deepseek");
        assert_eq!(derive_display_name("azure-openai"), "Azure Openai");
        assert_eq!(derive_display_name(DEFAULT_ID), "OpenAI-compatible");
        assert_eq!(derive_display_name("--"), "--");
    }
}
