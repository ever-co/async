//! # ever-async-llm-shared
//!
//! Everything every Ever Async LLM provider shares, so a provider crate is
//! reduced to its HTTP shape: the two prompts (classification and rewrite),
//! strict-JSON parsing of the classifier reply, rewrite cleanup, and an
//! OpenAI-compatible chat-completions request/response pair reused by the
//! openai, openrouter, grok, ollama and compat providers.
//!
//! The crate deliberately carries **no HTTP client**: it builds and reads
//! [`serde_json::Value`], leaving transport, auth headers and endpoints to
//! each provider. It depends only on `ever-async-core`, so the
//! "plugins depend on core and nothing else" rule still holds.
//!
//! Parsing never guesses. A reply that is not the demanded shape becomes
//! [`ever_async_core::AsyncError::Llm`]; the pipeline reads an LLM error as
//! "no opinion" and falls back to heuristics.

pub mod chat;
pub mod parse;
pub mod prompt;

// Flat re-exports: providers import from the crate root.
pub use chat::{chat_body, extract_chat_text};
pub use parse::{clean_rewrite, error_excerpt, parse_classification};
pub use prompt::{
    classify_system_prompt, classify_user_prompt, rewrite_system_prompt, rewrite_user_prompt,
};
