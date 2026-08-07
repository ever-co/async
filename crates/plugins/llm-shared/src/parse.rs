//! Reading model replies back into domain types.
//!
//! Models add markdown fences, narrate before answering, and wrap prose
//! around JSON they were told not to wrap. The classifier tolerates all three
//! at the *envelope* level and nothing at the *content* level: an unreadable
//! reply is an error, never a guessed verdict, because the pipeline acts on
//! what comes out of here.

use ever_async_core::{ArtifactKind, AsyncError, Classification, Missing, Result, Verdict};
use serde::Deserialize;

/// Non-2xx body excerpts are capped so an HTML error page can't flood logs.
const ERROR_EXCERPT_CHARS: usize = 200;

/// Openers a model uses when it narrates instead of just answering.
const PREAMBLE_OPENERS: &[&str] = &[
    "here's",
    "here is",
    "here you go",
    "sure",
    "certainly",
    "of course",
    "absolutely",
    "rewritten",
    "revised",
    "i've rewritten",
    "i have rewritten",
];

/// Quote pairs a model wraps a rewrite in. Symmetric pairs are only stripped
/// when the quote character appears nowhere else, so `"a" and "b"` survives.
const QUOTE_PAIRS: &[(char, char)] = &[
    ('"', '"'),
    ('\'', '\''),
    ('\u{201c}', '\u{201d}'),
    ('\u{2018}', '\u{2019}'),
    ('\u{00ab}', '\u{00bb}'),
];

/// The strict-JSON reply the classifier prompt demands. Private: providers
/// consume [`ever_async_core::Classification`], never the wire shape.
#[derive(Deserialize)]
struct ClassifyReply {
    verdict: String,
    confidence: f32,
    #[serde(default)]
    missing: Vec<String>,
    #[serde(default)]
    reasons: Vec<String>,
}

/// Parse a classifier reply into a [`Classification`].
///
/// Tolerates markdown fences and prose around the JSON object. Anything else
/// — a missing field, an unrecognized verdict, no JSON at all — is an
/// [`AsyncError::Llm`]: the pipeline must never act on a guessed verdict.
/// Unknown `missing` labels are dropped rather than mapped to a default, and
/// `confidence` is clamped into `0.0..=1.0`.
pub fn parse_classification(raw: &str) -> Result<Classification> {
    let stripped = strip_fences(raw);
    // Direct parse first so a genuine syntax error keeps its own message;
    // the span fallback is only for a model that wrapped the object in prose.
    let reply: ClassifyReply = match serde_json::from_str(stripped) {
        Ok(reply) => reply,
        Err(direct) => {
            let span = json_span(stripped).ok_or_else(|| {
                AsyncError::Llm(format!("classifier reply was not valid JSON: {direct}"))
            })?;
            tracing::debug!("classifier reply had prose around the JSON; extracted the object");
            serde_json::from_str(span)
                .map_err(|e| AsyncError::Llm(format!("classifier reply was not valid JSON: {e}")))?
        }
    };

    let verdict = match reply.verdict.trim().to_ascii_lowercase().as_str() {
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
        .filter_map(|label| match label.trim().to_ascii_lowercase().as_str() {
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

/// Normalize a rewrite reply into something the author can post verbatim:
/// no code fence, no narration line, no surrounding quotes.
pub fn clean_rewrite(raw: &str) -> String {
    // Fences are stripped twice: once around the whole reply, once around the
    // body a narration line was hiding ("Here's the rewrite:\n```\n...\n```").
    let body = strip_fences(raw);
    let body = strip_preamble(body);
    let body = strip_fences(body);
    strip_quotes(body.trim()).trim().to_string()
}

/// First [`ERROR_EXCERPT_CHARS`] characters of a body, ellipsized. Character-
/// based, so a truncated multi-byte body never splits a code point.
pub fn error_excerpt(body: &str) -> String {
    let mut cut: String = body.chars().take(ERROR_EXCERPT_CHARS).collect();
    if cut.len() < body.len() {
        cut.push('…');
    }
    cut
}

/// Strip an optional markdown code fence (with or without an info string)
/// wrapped around the body.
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

/// The outermost `{...}` span, for a reply that carried prose around the JSON.
fn json_span(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end > start {
        Some(&text[start..=end])
    } else {
        None
    }
}

/// Drop a leading narration line ("Here's the rewritten message:").
///
/// A rewrite may legitimately open "Here's the link: <url>", so the line must
/// both start with a known opener and either end at the colon or name the act
/// of rewriting.
fn strip_preamble(text: &str) -> &str {
    let Some((first, rest)) = text.split_once('\n') else {
        return text;
    };
    let rest = rest.trim_start();
    if rest.is_empty() {
        return text;
    }
    let head = first.trim();
    let lower = head.to_ascii_lowercase();
    let narrates = PREAMBLE_OPENERS.iter().any(|o| lower.starts_with(o));
    if narrates && (head.ends_with(':') || lower.contains("rewrit") || lower.contains("revis")) {
        rest
    } else {
        text
    }
}

/// Strip one layer of surrounding quotes.
fn strip_quotes(text: &str) -> &str {
    for &(open, close) in QUOTE_PAIRS {
        let Some(rest) = text.strip_prefix(open) else {
            continue;
        };
        let Some(inner) = rest.strip_suffix(close) else {
            continue;
        };
        // For `"…"` the same character opens and closes, so an inner
        // occurrence means these are two quotes, not one wrapper.
        if open == close && inner.contains(open) {
            continue;
        }
        return inner;
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_bare_clear_reply() {
        let raw = r#"{"verdict":"clear","confidence":0.92,"missing":[],"reasons":[]}"#;
        let c = parse_classification(raw).expect("clear reply parses");
        assert_eq!(c.verdict, Verdict::Clear);
        assert!(c.missing.is_empty());
        assert!(c.reasons.is_empty());
        assert!((c.confidence - 0.92).abs() < f32::EPSILON);
    }

    #[test]
    fn parses_a_fenced_reply_and_maps_every_missing_variant() {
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
    fn parses_a_bare_fence_without_an_info_string() {
        let raw = "```\n{\"verdict\":\"clear\",\"confidence\":0.5}\n```";
        let c = parse_classification(raw).expect("bare fence parses");
        assert_eq!(c.verdict, Verdict::Clear);
    }

    #[test]
    fn parses_json_wrapped_in_prose() {
        let raw = concat!(
            "Sure! Here is my assessment of the message:\n",
            "{\"verdict\":\"low_context\",\"confidence\":0.7,\"missing\":[\"details\"],",
            "\"reasons\":[\"Say what you need.\"]}\n",
            "Let me know if you want more detail.",
        );
        let c = parse_classification(raw).expect("prose-wrapped reply parses");
        assert_eq!(c.verdict, Verdict::LowContext);
        assert_eq!(c.missing, vec![Missing::Details]);
        assert_eq!(c.reasons, vec!["Say what you need.".to_string()]);
    }

    #[test]
    fn malformed_replies_are_errors() {
        for raw in [
            "The message looks fine to me!",
            "",
            "{\"verdict\":\"clear\"}",                    // no confidence
            "{\"verdict\":\"maybe\",\"confidence\":0.5}", // unrecognized verdict
            "{not json at all}",
        ] {
            let err = parse_classification(raw).unwrap_err();
            assert!(matches!(err, AsyncError::Llm(_)), "raw: {raw}");
        }
    }

    #[test]
    fn confidence_is_clamped_into_range() {
        let high = parse_classification(r#"{"verdict":"clear","confidence":7.5}"#)
            .expect("high confidence parses");
        assert!((high.confidence - 1.0).abs() < f32::EPSILON);

        let low = parse_classification(r#"{"verdict":"low_context","confidence":-3.0}"#)
            .expect("negative confidence parses");
        assert!((low.confidence - 0.0).abs() < f32::EPSILON);
    }

    #[test]
    fn clean_rewrite_strips_fences_quotes_and_preamble() {
        assert_eq!(clean_rewrite("  Hello team  "), "Hello team");
        assert_eq!(clean_rewrite("```\nHello team\n```"), "Hello team");
        assert_eq!(clean_rewrite("```text\nHello team\n```"), "Hello team");
        assert_eq!(clean_rewrite("\"Hello team\""), "Hello team");
        assert_eq!(clean_rewrite("\u{201c}Hello team\u{201d}"), "Hello team");
        assert_eq!(
            clean_rewrite("Here's the rewritten message:\nHello team"),
            "Hello team"
        );
        assert_eq!(
            clean_rewrite("Sure! Here is a revised version.\n\nHello team"),
            "Hello team"
        );
        assert_eq!(
            clean_rewrite("Here's the rewrite:\n```\nHello team\n```"),
            "Hello team"
        );
    }

    #[test]
    fn clean_rewrite_keeps_a_message_that_only_looks_like_a_preamble() {
        // A real rewrite may open with "Here's …" and carry content inline.
        let raw = "Here's the PR link: https://example.com/pr/1\nPlease review by Friday.";
        assert_eq!(clean_rewrite(raw), raw);
        // Two quoted fragments are not one quoted wrapper.
        assert_eq!(clean_rewrite("\"one\" and \"two\""), "\"one\" and \"two\"");
    }

    #[test]
    fn error_excerpt_truncates_on_character_boundaries() {
        let short = "not found";
        assert_eq!(error_excerpt(short), short);

        let long = "é".repeat(500);
        let cut = error_excerpt(&long);
        assert_eq!(cut.chars().count(), ERROR_EXCERPT_CHARS + 1);
        assert!(cut.ends_with('…'));
    }
}
