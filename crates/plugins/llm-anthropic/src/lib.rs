//! Anthropic LLM provider — classifies the ambiguous middle and suggests
//! message rewrites via the Claude Messages API.
//!
//! The provider is deliberately narrow: two prompts, strict-JSON replies for
//! classification, and errors (never guesses) on anything malformed — the
//! pipeline treats an LLM error as "no opinion" and falls back to heuristics.

use std::time::Duration;

use ever_async_core::{
    async_trait, section_secret, section_str, ArtifactKind, AsyncError, Charter, Classification,
    ContextItem, InboundEvent, LlmProvider, Missing, PluginInfo, PluginKind, PluginSection, Result,
    Verdict,
};
use serde::Deserialize;

const DEFAULT_MODEL: &str = "claude-haiku-4-5-20251001";
const DEFAULT_API_BASE: &str = "https://api.anthropic.com";
const DEFAULT_MAX_TOKENS: u32 = 512;
const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Non-2xx body excerpts are capped so an HTML error page can't flood logs.
const ERROR_EXCERPT_CHARS: usize = 300;

/// The exact reply shape the classifier must produce; cited verbatim in the
/// system prompt so the model has no format latitude.
const CLASSIFY_SCHEMA: &str = r#"{"verdict":"clear"|"low_context","confidence":0.0-1.0,"missing":["details"|"link"|"recipients"],"reasons":["short human sentence for the author"]}"#;

/// [`LlmProvider`] backed by the Anthropic Messages API.
pub struct AnthropicProvider {
    client: reqwest::Client,
    api_key: String,
    model: String,
    api_base: String,
    max_tokens: u32,
}

impl AnthropicProvider {
    /// Build from the `[llm]` config section.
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
    /// first content block's text. Error messages carry the status and a body
    /// excerpt — never the API key.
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
                excerpt(&text)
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
        PluginInfo {
            id: "anthropic".to_string(),
            name: "Anthropic Claude".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            kind: PluginKind::Llm,
        }
    }

    async fn classify(&self, event: &InboundEvent, charter: &Charter) -> Result<Classification> {
        let system = format!(
            "You are an async-communication reviewer. Judge ONLY whether the chat message \
             below gives readers enough context to act on it without a discovery round-trip \
             (\"what do you need?\", \"which PR?\", \"who is this for?\"). Judge it against \
             the team charter:\n\n{charter}\nAnswer with STRICT JSON only — no prose, no \
             markdown, no code fences:\n{schema}\n`missing` names what the message lacks; \
             `reasons` are short sentences addressed to the author, suitable for a private \
             nudge. When the message is fine, answer verdict \"clear\" with empty `missing` \
             and `reasons`.",
            charter = charter.render(),
            schema = CLASSIFY_SCHEMA,
        );
        let placement = if event.is_thread_reply() {
            "a thread reply"
        } else {
            "a top-level message"
        };
        let user = format!(
            "Message ({placement}, {links} link(s) included):\n{text}",
            links = event.links.len(),
            text = event.text,
        );

        let reply = self.complete(&system, &user).await?;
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
        let system = format!(
            "Rewrite the user's chat message so it follows the team charter below. Keep the \
             author's voice and language. Weave in the provided context items (title + URL) \
             where they belong. Stay under 120 words. Return ONLY the rewritten message — no \
             preamble, no explanation, no surrounding quotes.\n\nCharter:\n{charter}",
            charter = charter.render(),
        );
        let mut user = format!("Message:\n{}\n", event.text);
        if context.is_empty() {
            user.push_str("\nNo resolved context items — improve wording and structure only.");
        } else {
            user.push_str("\nResolved context items:\n");
            for item in context {
                user.push_str(&format!("- {} — {}\n", item.title, item.url));
            }
        }

        let reply = self.complete(&system, &user).await?;
        Ok(reply.trim().to_string())
    }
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

/// The strict-JSON reply the classifier prompt demands.
#[derive(Deserialize)]
struct ClassifyReply {
    verdict: String,
    confidence: f32,
    #[serde(default)]
    missing: Vec<String>,
    #[serde(default)]
    reasons: Vec<String>,
}

/// Parse a classifier reply into a [`Classification`]. Anything that is not
/// the demanded strict JSON is an error — the pipeline must never act on a
/// guessed verdict.
fn parse_classification(raw: &str) -> Result<Classification> {
    let reply: ClassifyReply = serde_json::from_str(strip_fences(raw))
        .map_err(|e| AsyncError::Llm(format!("classifier reply was not valid JSON: {e}")))?;
    let verdict = match reply.verdict.as_str() {
        "clear" => Verdict::Clear,
        "low_context" => Verdict::LowContext,
        other => {
            return Err(AsyncError::Llm(format!(
                "classifier verdict `{other}` is not recognized"
            )))
        }
    };
    let missing = reply
        .missing
        .iter()
        .filter_map(|label| match label.as_str() {
            "details" => Some(Missing::Details),
            "link" => Some(Missing::Link {
                artifact: ArtifactKind::Other,
            }),
            "recipients" => Some(Missing::Recipients),
            _ => None, // Unknown labels are dropped, never guessed at.
        })
        .collect();
    Ok(Classification {
        verdict,
        missing,
        reasons: reply.reasons,
        confidence: reply.confidence.clamp(0.0, 1.0),
    })
}

/// Strip an optional Markdown code fence (with or without a language tag)
/// wrapped around the JSON body.
fn strip_fences(raw: &str) -> &str {
    let trimmed = raw.trim();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    // Drop the info string ("json") up to and including the first newline.
    let rest = match rest.find('\n') {
        Some(idx) => &rest[idx + 1..],
        None => rest,
    };
    let rest = rest.trim_end();
    rest.strip_suffix("```").unwrap_or(rest).trim()
}

/// First `ERROR_EXCERPT_CHARS` characters of an error body, ellipsized.
fn excerpt(body: &str) -> String {
    let mut cut: String = body.chars().take(ERROR_EXCERPT_CHARS).collect();
    if cut.len() < body.len() {
        cut.push('…');
    }
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_clear_reply() {
        let raw = r#"{"verdict":"clear","confidence":0.92,"missing":[],"reasons":[]}"#;
        let c = parse_classification(raw).expect("clear reply parses");
        assert_eq!(c.verdict, Verdict::Clear);
        assert!(c.missing.is_empty());
        assert!(c.reasons.is_empty());
        assert!((c.confidence - 0.92).abs() < f32::EPSILON);
    }

    #[test]
    fn parses_fenced_low_context_reply_and_maps_missing() {
        let raw = concat!(
            "```json\n",
            "{\"verdict\":\"low_context\",\"confidence\":0.8,",
            "\"missing\":[\"link\",\"details\",\"recipients\",\"telepathy\"],",
            "\"reasons\":[\"No link to the PR.\"]}\n",
            "```",
        );
        let c = parse_classification(raw).expect("fenced reply parses");
        assert_eq!(c.verdict, Verdict::LowContext);
        // "telepathy" is unknown and must be ignored, not guessed at.
        assert_eq!(
            c.missing,
            vec![
                Missing::Link {
                    artifact: ArtifactKind::Other
                },
                Missing::Details,
                Missing::Recipients,
            ]
        );
        assert_eq!(c.reasons, vec!["No link to the PR.".to_string()]);
    }

    #[test]
    fn malformed_reply_is_an_error() {
        let err = parse_classification("The message looks fine to me!").unwrap_err();
        assert!(matches!(err, AsyncError::Llm(_)));
    }
}
