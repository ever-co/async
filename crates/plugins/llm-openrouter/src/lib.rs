//! OpenRouter LLM provider — one key, hundreds of models, and a live catalog.
//!
//! OpenRouter is the flagship provider for *choosing* a model: the same key
//! reaches every vendor, so the model id is the only thing a team changes when
//! they want cheaper, faster, or smarter. [`OpenRouterProvider::list_models`]
//! feeds the dashboard's model picker straight from `GET /models`, which means
//! it must survive whatever the catalog omits — a missing name, price, or
//! context window drops that field, never the model.
//!
//! The wire shape is OpenAI-compatible, so prompts, strict-JSON parsing and
//! the request body come from `ever-async-llm-shared`; this crate only adds
//! the endpoint, the auth and attribution headers, and OpenRouter's own
//! `provider` routing preferences.

use std::time::Duration;

use ever_async_core::{
    async_trait, section_bool, section_int, section_secret, section_str, AsyncError, Charter,
    Classification, ContextItem, InboundEvent, LlmProvider, ModelInfo, PluginInfo, PluginKind,
    PluginSection, Result,
};
use ever_async_llm_shared::{
    chat_body, classify_system_prompt, classify_user_prompt, clean_rewrite, error_excerpt,
    extract_chat_text, parse_classification, rewrite_system_prompt, rewrite_user_prompt,
};
use serde_json::{json, Value};

/// Namespaced "vendor/model" id. Sonnet is the default because the ambiguous
/// middle is a judgement call, and a wrong nudge costs more than a token.
const DEFAULT_MODEL: &str = "anthropic/claude-sonnet-5";
const DEFAULT_API_BASE: &str = "https://openrouter.ai/api/v1";
const DEFAULT_MAX_TOKENS: u32 = 512;
/// `max_tokens` is clamped, not rejected: too low truncates the classifier's
/// JSON mid-object, too high just burns budget on a reply we cap at 120 words.
const MIN_MAX_TOKENS: i64 = 64;
const MAX_MAX_TOKENS: i64 = 4096;
/// Sent as `X-Title`; OpenRouter shows it on its public app leaderboards.
const DEFAULT_APP_NAME: &str = "Ever Async";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Catalog prices are per token; pickers show them per million.
const TOKENS_PER_UNIT: f64 = 1_000_000.0;

/// [`LlmProvider`] backed by OpenRouter's OpenAI-compatible chat completions.
pub struct OpenRouterProvider {
    client: reqwest::Client,
    api_key: String,
    model: String,
    api_base: String,
    max_tokens: u32,
    site_url: Option<String>,
    app_name: String,
    /// Upstream providers to try, in order. Empty means "let OpenRouter route".
    provider_order: Vec<String>,
    /// `None` leaves OpenRouter's default (fallbacks allowed) untouched.
    allow_fallbacks: Option<bool>,
}

impl OpenRouterProvider {
    /// Build from an `[llm.providers.openrouter]` section.
    ///
    /// Keys: `api_key_env` (required — names the env var holding the key),
    /// `model` (default `anthropic/claude-sonnet-5`), `api_base` (default
    /// `https://openrouter.ai/api/v1`), `max_tokens` (default 512, clamped to
    /// 64..=4096), `site_url` + `app_name` (attribution, sent as
    /// `HTTP-Referer` and `X-Title`), `provider_order` (array of upstream
    /// provider slugs to pin routing) and `allow_fallbacks` (bool).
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
        let app_name =
            section_str(section, "app_name").unwrap_or_else(|| DEFAULT_APP_NAME.to_string());
        // A TOML array of provider slugs; non-string and blank entries are
        // dropped rather than forwarded as a routing rule nobody meant.
        let provider_order = section
            .get("provider_order")
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str())
                    .map(str::trim)
                    .filter(|slug| !slug.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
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
            site_url: section_str(section, "site_url"),
            app_name,
            provider_order,
            allow_fallbacks: section_bool(section, "allow_fallbacks"),
        })
    }

    /// OpenRouter's `provider` routing object, or `None` when nothing is
    /// pinned — the key must be absent, not empty, or OpenRouter reads an
    /// empty order as "no provider is acceptable".
    fn provider_preferences(&self) -> Option<Value> {
        let mut prefs = serde_json::Map::new();
        if !self.provider_order.is_empty() {
            prefs.insert("order".to_string(), json!(self.provider_order));
        }
        if let Some(allow) = self.allow_fallbacks {
            prefs.insert("allow_fallbacks".to_string(), json!(allow));
        }
        if prefs.is_empty() {
            None
        } else {
            Some(Value::Object(prefs))
        }
    }

    /// The shared OpenAI-compatible body plus OpenRouter's routing object.
    fn request_body(&self, system: &str, user: &str, json_mode: bool) -> Value {
        let mut body = chat_body(&self.model, system, user, self.max_tokens, json_mode);
        let prefs = self.provider_preferences();
        if let (Some(prefs), Some(object)) = (prefs, body.as_object_mut()) {
            object.insert("provider".to_string(), prefs);
        }
        body
    }

    /// Attribution headers. OpenRouter credits the calling app on its public
    /// leaderboards from these; `HTTP-Referer` is only sent when configured.
    fn attribution_headers(&self) -> Vec<(&'static str, String)> {
        let mut headers = Vec::with_capacity(2);
        if let Some(site) = &self.site_url {
            headers.push(("HTTP-Referer", site.clone()));
        }
        headers.push(("X-Title", self.app_name.clone()));
        headers
    }

    /// Auth + attribution on any request to the API.
    fn with_headers(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let mut builder = builder.bearer_auth(&self.api_key);
        for (name, value) in self.attribution_headers() {
            builder = builder.header(name, value);
        }
        builder
    }

    /// One system + one user turn against `POST {api_base}/chat/completions`.
    /// Error messages carry the status and a body excerpt — never the key.
    async fn complete(&self, system: &str, user: &str, json_mode: bool) -> Result<String> {
        let body = self.request_body(system, user, json_mode);
        let response = self
            .with_headers(
                self.client
                    .post(format!("{}/chat/completions", self.api_base)),
            )
            // `.json` sets `content-type: application/json`.
            .json(&body)
            .send()
            .await
            .map_err(|e| AsyncError::Llm(format!("openrouter request failed: {e}")))?;

        let text = read_body(response, "chat completion").await?;
        let parsed: Value = serde_json::from_str(&text)
            .map_err(|e| AsyncError::Llm(format!("openrouter response parse failed: {e}")))?;
        extract_chat_text(&parsed)
    }
}

#[async_trait]
impl LlmProvider for OpenRouterProvider {
    fn info(&self) -> PluginInfo {
        PluginInfo::new(
            "openrouter",
            "OpenRouter",
            env!("CARGO_PKG_VERSION"),
            PluginKind::Llm,
        )
        .with_model(self.model.as_str())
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
            model = %self.model,
            verdict = ?classification.verdict,
            confidence = classification.confidence,
            "openrouter classified message"
        );
        Ok(classification)
    }

    async fn suggest_rewrite(
        &self,
        event: &InboundEvent,
        context: &[ContextItem],
        charter: &Charter,
    ) -> Result<String> {
        // No JSON mode: a rewrite is prose the author posts verbatim.
        let reply = self
            .complete(
                &rewrite_system_prompt(charter),
                &rewrite_user_prompt(event, context),
                false,
            )
            .await?;
        Ok(clean_rewrite(&reply))
    }

    /// The live catalog behind the dashboard's model picker.
    ///
    /// `GET /models` is public, but the key still goes along so a gateway that
    /// gates the catalog per account returns that account's models.
    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        let response = self
            .with_headers(self.client.get(format!("{}/models", self.api_base)))
            .send()
            .await
            .map_err(|e| AsyncError::Llm(format!("openrouter model list failed: {e}")))?;

        let text = read_body(response, "model list").await?;
        let parsed: Value = serde_json::from_str(&text)
            .map_err(|e| AsyncError::Llm(format!("openrouter model list parse failed: {e}")))?;
        let models = models_from_catalog(&parsed)?;
        tracing::debug!(count = models.len(), "openrouter model catalog");
        Ok(models)
    }
}

/// Read a response body, turning any non-2xx into an [`AsyncError::Llm`] that
/// carries a capped excerpt instead of a whole HTML error page.
async fn read_body(response: reqwest::Response, what: &str) -> Result<String> {
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|e| AsyncError::Llm(format!("openrouter {what} read failed: {e}")))?;
    if !status.is_success() {
        return Err(AsyncError::Llm(format!(
            "openrouter {what} returned {status}: {}",
            error_excerpt(&text)
        )));
    }
    Ok(text)
}

/// Map a `GET /models` payload into picker entries, sorted by id.
///
/// A payload without a `data` array is a wrong shape and errors; anything
/// missing *inside* an entry is tolerated, because a model with no published
/// price is still a model a team can select.
fn models_from_catalog(catalog: &Value) -> Result<Vec<ModelInfo>> {
    let entries = catalog
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            AsyncError::Llm(format!(
                "openrouter model list had no `data` array: {}",
                error_excerpt(&catalog.to_string())
            ))
        })?;
    let mut models: Vec<ModelInfo> = entries.iter().filter_map(model_from_entry).collect();
    models.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(models)
}

/// One catalog entry. `None` only when the entry has no usable id — without
/// one there is nothing to select.
fn model_from_entry(entry: &Value) -> Option<ModelInfo> {
    let id = entry.get("id").and_then(Value::as_str).map(str::trim)?;
    if id.is_empty() {
        return None;
    }
    let name = entry
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(id);
    Some(ModelInfo {
        id: id.to_string(),
        name: name.to_string(),
        context_length: entry.get("context_length").and_then(Value::as_u64),
        pricing: render_pricing(entry.get("pricing")),
    })
}

/// Render `pricing.prompt` / `pricing.completion` as "$3/M in · $15/M out".
///
/// Both sides must be present and parseable: half a price line reads as a
/// discount in a picker, so an incomplete pair drops the field entirely.
fn render_pricing(pricing: Option<&Value>) -> Option<String> {
    let pricing = pricing?;
    let prompt = per_million(pricing.get("prompt"))?;
    let completion = per_million(pricing.get("completion"))?;
    Some(format!("${prompt}/M in · ${completion}/M out"))
}

/// Per-token price → per-million-token amount, at most two decimals.
///
/// OpenRouter publishes these as decimal *strings* ("0.000003"); numbers are
/// accepted too, since gateways that mimic the API sometimes send them.
fn per_million(value: Option<&Value>) -> Option<String> {
    let per_token = match value? {
        Value::String(raw) => raw.trim().parse::<f64>().ok()?,
        Value::Number(raw) => raw.as_f64()?,
        _ => return None,
    };
    if !per_token.is_finite() || per_token < 0.0 {
        return None;
    }
    Some(trim_decimals(per_token * TOKENS_PER_UNIT))
}

/// Two-decimal formatting without the trailing noise: 3.00 → "3", 0.25 → "0.25".
fn trim_decimals(value: f64) -> String {
    let text = format!("{value:.2}");
    match text.split_once('.') {
        Some(_) => text.trim_end_matches('0').trim_end_matches('.').to_string(),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::toml;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Build a provider from a TOML fragment, resolving `api_key` through a
    /// test-local env var. Each call uses a fresh var name so tests running in
    /// parallel never read each other's.
    fn provider(extra: &str) -> OpenRouterProvider {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let var = format!(
            "EVER_ASYNC_TEST_OPENROUTER_KEY_{}",
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        std::env::set_var(&var, "test-key-not-a-real-one");
        let section: PluginSection = toml::from_str(&format!("api_key_env = \"{var}\"\n{extra}"))
            .expect("test section parses");
        OpenRouterProvider::from_config(&section).expect("provider builds")
    }

    /// A trimmed-down but shape-accurate `GET /models` payload.
    fn catalog_fixture() -> Value {
        json!({
            "data": [
                {
                    "id": "openai/gpt-5-mini",
                    "name": "OpenAI: GPT-5 Mini",
                    "context_length": 400_000,
                    "pricing": {
                        "prompt": "0.00000025",
                        "completion": "0.000002",
                        "image": "0",
                    },
                },
                {
                    "id": "anthropic/claude-sonnet-5",
                    "name": "Anthropic: Claude Sonnet 5",
                    "context_length": 200_000,
                    "pricing": { "prompt": "0.000003", "completion": "0.000015" },
                },
                {
                    // No name and no pricing at all — still selectable.
                    "id": "meta-llama/llama-4-maverick:free",
                    "context_length": 131_072,
                },
                {
                    // No id — nothing to select, so it is dropped.
                    "name": "an entry with no id",
                },
            ]
        })
    }

    #[test]
    fn from_config_applies_documented_defaults() {
        let p = provider("");
        assert_eq!(p.model, "anthropic/claude-sonnet-5");
        assert_eq!(p.api_base, "https://openrouter.ai/api/v1");
        assert_eq!(p.max_tokens, 512);
        assert_eq!(p.app_name, "Ever Async");
        assert!(p.site_url.is_none());
        assert!(p.provider_order.is_empty());
        assert!(p.allow_fallbacks.is_none());
    }

    #[test]
    fn from_config_reads_every_override_and_trims_the_base() {
        let p = provider(
            r#"
            model = "openai/gpt-5-mini"
            api_base = "https://gateway.internal/api/v1/"
            max_tokens = 1024
            site_url = "https://everasync.co"
            app_name = "Ever Async (staging)"
            provider_order = ["anthropic", "", "together"]
            allow_fallbacks = false
            "#,
        );
        assert_eq!(p.model, "openai/gpt-5-mini");
        assert_eq!(p.api_base, "https://gateway.internal/api/v1");
        assert_eq!(p.max_tokens, 1024);
        assert_eq!(p.site_url.as_deref(), Some("https://everasync.co"));
        assert_eq!(p.app_name, "Ever Async (staging)");
        assert_eq!(p.provider_order, vec!["anthropic", "together"]);
        assert_eq!(p.allow_fallbacks, Some(false));
    }

    #[test]
    fn max_tokens_is_clamped_not_rejected() {
        assert_eq!(provider("max_tokens = 1").max_tokens, 64);
        assert_eq!(provider("max_tokens = 999999").max_tokens, 4096);
        assert_eq!(provider("max_tokens = -8").max_tokens, 64);
    }

    #[test]
    fn body_carries_provider_routing_when_configured() {
        let p = provider(
            r#"
            provider_order = ["anthropic", "google-vertex"]
            allow_fallbacks = false
            "#,
        );
        let body = p.request_body("system", "user", true);
        assert_eq!(body["provider"]["order"][0], "anthropic");
        assert_eq!(body["provider"]["order"][1], "google-vertex");
        assert_eq!(body["provider"]["allow_fallbacks"], false);
        // The shared body is untouched by the merge.
        assert_eq!(body["model"], "anthropic/claude-sonnet-5");
        assert_eq!(body["max_tokens"], 512);
        assert_eq!(body["messages"][0]["content"], "system");
        assert_eq!(body["messages"][1]["content"], "user");
        assert_eq!(body["response_format"]["type"], "json_object");
    }

    #[test]
    fn body_omits_the_provider_key_entirely_when_unset() {
        let body = provider("").request_body("system", "user", false);
        assert!(body.get("provider").is_none());
        assert!(body.get("response_format").is_none());
    }

    #[test]
    fn body_carries_only_the_configured_half_of_the_routing_object() {
        let order_only = provider("provider_order = [\"fireworks\"]").request_body("s", "u", false);
        assert_eq!(order_only["provider"]["order"][0], "fireworks");
        assert!(order_only["provider"].get("allow_fallbacks").is_none());

        let flag_only = provider("allow_fallbacks = true").request_body("s", "u", false);
        assert_eq!(flag_only["provider"]["allow_fallbacks"], true);
        assert!(flag_only["provider"].get("order").is_none());
    }

    #[test]
    fn attribution_headers_carry_the_title_and_the_optional_referer() {
        let bare = provider("").attribution_headers();
        assert_eq!(bare, vec![("X-Title", "Ever Async".to_string())]);

        let attributed = provider("site_url = \"https://everasync.co\"").attribution_headers();
        assert_eq!(
            attributed,
            vec![
                ("HTTP-Referer", "https://everasync.co".to_string()),
                ("X-Title", "Ever Async".to_string()),
            ]
        );
    }

    #[test]
    fn pricing_renders_per_million_from_per_token_strings() {
        let fixture = json!({ "prompt": "0.000003", "completion": "0.000015" });
        assert_eq!(
            render_pricing(Some(&fixture)).as_deref(),
            Some("$3/M in · $15/M out")
        );

        let fractional = json!({ "prompt": "0.00000025", "completion": "0.000002" });
        assert_eq!(
            render_pricing(Some(&fractional)).as_deref(),
            Some("$0.25/M in · $2/M out")
        );

        // Free models publish "0" on both sides.
        let free = json!({ "prompt": "0", "completion": "0" });
        assert_eq!(
            render_pricing(Some(&free)).as_deref(),
            Some("$0/M in · $0/M out")
        );

        // Numbers, not strings, from an API-compatible gateway.
        let numeric = json!({ "prompt": 0.000_001, "completion": 0.000_01 });
        assert_eq!(
            render_pricing(Some(&numeric)).as_deref(),
            Some("$1/M in · $10/M out")
        );
    }

    #[test]
    fn pricing_is_dropped_when_either_side_is_missing_or_unparseable() {
        assert!(render_pricing(None).is_none());
        assert!(render_pricing(Some(&json!({}))).is_none());
        assert!(render_pricing(Some(&json!({ "prompt": "0.000003" }))).is_none());
        assert!(render_pricing(Some(&json!({ "completion": "0.000015" }))).is_none());
        assert!(
            render_pricing(Some(&json!({ "prompt": "n/a", "completion": "0.000015" }))).is_none()
        );
        assert!(render_pricing(Some(&json!({ "prompt": null, "completion": null }))).is_none());
        assert!(render_pricing(Some(&json!("free"))).is_none());
    }

    #[test]
    fn catalog_maps_sorts_and_survives_missing_fields() {
        let models = models_from_catalog(&catalog_fixture()).expect("fixture maps");

        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "anthropic/claude-sonnet-5",
                "meta-llama/llama-4-maverick:free",
                "openai/gpt-5-mini",
            ],
            "sorted by id, and the entry without an id is dropped"
        );

        let sonnet = &models[0];
        assert_eq!(sonnet.name, "Anthropic: Claude Sonnet 5");
        assert_eq!(sonnet.context_length, Some(200_000));
        assert_eq!(sonnet.pricing.as_deref(), Some("$3/M in · $15/M out"));

        let llama = &models[1];
        // No published name: the id is the label.
        assert_eq!(llama.name, "meta-llama/llama-4-maverick:free");
        assert_eq!(llama.context_length, Some(131_072));
        assert!(llama.pricing.is_none());

        let mini = &models[2];
        assert_eq!(mini.pricing.as_deref(), Some("$0.25/M in · $2/M out"));
        assert_eq!(mini.context_length, Some(400_000));
    }

    #[test]
    fn catalog_without_a_data_array_is_an_error() {
        for payload in [
            json!({}),
            json!({ "data": "not an array" }),
            json!({ "error": { "message": "unauthorized" } }),
        ] {
            let err = models_from_catalog(&payload).unwrap_err();
            assert!(matches!(err, AsyncError::Llm(_)), "payload: {payload}");
        }
        // An empty catalog is a valid answer, not a failure.
        let empty = models_from_catalog(&json!({ "data": [] })).expect("empty catalog maps");
        assert!(empty.is_empty());
    }

    #[test]
    fn catalog_errors_never_carry_the_whole_body() {
        let payload = json!({ "padding": "x".repeat(5_000) });
        let AsyncError::Llm(message) = models_from_catalog(&payload).unwrap_err() else {
            panic!("expected an Llm error");
        };
        assert!(message.chars().count() < 400);
    }

    #[test]
    fn info_reports_the_registry_id_and_the_selected_model() {
        let info = provider("model = \"openai/gpt-5-mini\"").info();
        assert_eq!(info.id, "openrouter");
        assert_eq!(info.kind, PluginKind::Llm);
        assert_eq!(info.model.as_deref(), Some("openai/gpt-5-mini"));
    }
}
