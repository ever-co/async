//! The OpenAI-compatible chat-completions shape.
//!
//! `POST /v1/chat/completions` is the de-facto lingua franca: openai,
//! openrouter, grok, ollama and any self-hosted gateway speak it. Only the
//! base URL and the auth header differ, so those providers keep their HTTP
//! call and borrow the body/response mapping from here.
//!
//! No HTTP client lives in this crate: [`chat_body`] returns a
//! [`serde_json::Value`] to hand to a client, and [`extract_chat_text`] reads
//! one back.

use ever_async_core::{AsyncError, Result};
use serde_json::{json, Value};

use crate::parse::error_excerpt;

/// Build a two-turn chat-completions request body.
///
/// `json_mode` adds `response_format: {"type":"json_object"}`, which the
/// classifier wants and the rewrite must not have — a rewrite is prose.
/// Gateways that ignore the field degrade gracefully: the classifier parser
/// already tolerates fences and prose around the object.
pub fn chat_body(model: &str, system: &str, user: &str, max_tokens: u32, json_mode: bool) -> Value {
    let mut body = json!({
        "model": model,
        "messages": [
            { "role": "system", "content": system },
            { "role": "user", "content": user },
        ],
        "max_tokens": max_tokens,
    });
    if json_mode {
        if let Some(object) = body.as_object_mut() {
            object.insert(
                "response_format".to_string(),
                json!({ "type": "json_object" }),
            );
        }
    }
    body
}

/// Read `choices[0].message.content` out of a chat-completions response.
///
/// Errors carry a short excerpt of the offending value — enough to debug a
/// gateway that answers a different shape, never the whole body.
pub fn extract_chat_text(response: &Value) -> Result<String> {
    let choice = response
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .ok_or_else(|| {
            AsyncError::Llm(format!(
                "chat response had no choices: {}",
                error_excerpt(&response.to_string())
            ))
        })?;
    let content = choice
        .pointer("/message/content")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            AsyncError::Llm(format!(
                "chat choice had no message content: {}",
                error_excerpt(&choice.to_string())
            ))
        })?;
    Ok(content.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_body_carries_both_turns_and_the_token_cap() {
        let body = chat_body("gpt-5-mini", "be terse", "hello", 512, false);
        assert_eq!(body["model"], "gpt-5-mini");
        assert_eq!(body["max_tokens"], 512);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][0]["content"], "be terse");
        assert_eq!(body["messages"][1]["role"], "user");
        assert_eq!(body["messages"][1]["content"], "hello");
        assert!(body.get("response_format").is_none());
    }

    #[test]
    fn chat_body_requests_json_mode_when_asked() {
        let body = chat_body("gpt-5-mini", "be terse", "hello", 256, true);
        assert_eq!(body["response_format"]["type"], "json_object");
    }

    #[test]
    fn extract_chat_text_reads_the_first_choice() {
        let response = json!({
            "choices": [
                { "message": { "role": "assistant", "content": "the answer" } },
                { "message": { "role": "assistant", "content": "ignored" } },
            ]
        });
        let text = extract_chat_text(&response).expect("well-formed response reads");
        assert_eq!(text, "the answer");
    }

    #[test]
    fn extract_chat_text_errors_on_unexpected_shapes() {
        for response in [
            json!({}),
            json!({ "choices": [] }),
            json!({ "choices": [{ "text": "wrong field" }] }),
            json!({ "error": { "message": "model not found" } }),
        ] {
            let err = extract_chat_text(&response).unwrap_err();
            assert!(matches!(err, AsyncError::Llm(_)), "response: {response}");
        }
    }

    #[test]
    fn extract_chat_text_errors_never_carry_the_whole_body() {
        let response = json!({ "choices": [{ "message": { "content": null } }],
                               "padding": "x".repeat(5_000) });
        let AsyncError::Llm(message) = extract_chat_text(&response).unwrap_err() else {
            panic!("expected an Llm error");
        };
        assert!(message.chars().count() < 400);
    }
}
