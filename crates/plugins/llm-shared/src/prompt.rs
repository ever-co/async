//! The prompts every provider sends.
//!
//! Two jobs, two prompt pairs. Classification asks for strict JSON so the
//! reply is machine-readable; rewriting asks for bare prose so the author can
//! post it verbatim. Both cite the team charter — the bot enforces the team's
//! rules, never its own opinions.

use ever_async_core::{Charter, ContextItem, InboundEvent};

/// The exact reply shape the classifier must produce; cited verbatim in the
/// system prompt so the model has no format latitude.
const CLASSIFY_SCHEMA: &str = r#"{"verdict":"clear"|"low_context","confidence":0.0-1.0,"missing":["details"|"link"|"recipients"],"reasons":["short second-person sentence addressed to the author"]}"#;

/// Word budget for a rewrite. A suggestion longer than the original costs the
/// author time instead of saving it, and the nudge stops being worth clicking.
const REWRITE_MAX_WORDS: usize = 120;

/// System prompt for classification: the reviewer persona, the charter, and
/// the strict-JSON contract.
pub fn classify_system_prompt(charter: &Charter) -> String {
    format!(
        "You are an async-communication reviewer. Judge ONLY whether the chat message below \
         gives readers enough context to act on it without a discovery round-trip (\"what do \
         you need?\", \"which PR?\", \"who is this for?\"). Do not judge tone, spelling, \
         seniority, or whether you agree with the message. Judge it against the team \
         charter:\n\n{charter}\nAnswer with STRICT JSON only — no prose, no explanation, no \
         markdown code fences:\n{schema}\n`missing` names what the message lacks and uses only \
         those three labels; `reasons` are short sentences addressed to the author in the \
         second person, suitable for a private nudge. When the message is fine, answer verdict \
         \"clear\" with empty `missing` and `reasons`.",
        charter = charter.render(),
        schema = CLASSIFY_SCHEMA,
    )
}

/// User prompt for classification: the message text plus the facts the model
/// cannot see from the text alone — placement in the conversation, how many
/// links it carries, and how many people it tags.
pub fn classify_user_prompt(event: &InboundEvent) -> String {
    let placement = if event.is_thread_reply() {
        "a thread reply"
    } else {
        "a top-level message"
    };
    format!(
        "Message ({placement}, {links} link(s) included, {mentions} person/people tagged):\n{text}",
        links = event.links.len(),
        mentions = event.mentions.len(),
        text = event.text,
    )
}

/// System prompt for the rewrite suggestion. The reply is posted by the
/// author as-is, so it must be the message and nothing else.
pub fn rewrite_system_prompt(charter: &Charter) -> String {
    format!(
        "Rewrite the user's chat message so it follows the team charter below. Keep the \
         author's voice and keep the author's language — if the message is not in English, \
         answer in that same language. Weave in the provided context items (title + URL) where \
         they belong; invent nothing that was not supplied. Stay under {max_words} words. \
         Return ONLY the rewritten message — no preamble, no explanation, no surrounding \
         quotes, no markdown code fences.\n\nCharter:\n{charter}",
        max_words = REWRITE_MAX_WORDS,
        charter = charter.render(),
    )
}

/// User prompt for the rewrite: the original message plus whatever the
/// connectors resolved. An empty `context` is normal — most messages need
/// better wording, not more links.
pub fn rewrite_user_prompt(event: &InboundEvent, context: &[ContextItem]) -> String {
    let mut user = format!("Message:\n{}\n", event.text);
    if context.is_empty() {
        user.push_str("\nNo resolved context items — improve wording and structure only.");
        return user;
    }
    user.push_str("\nResolved context items:\n");
    for item in context {
        user.push_str(&format!("- {} — {}", item.title, item.url));
        if !item.status.is_empty() {
            user.push_str(&format!(" ({})", item.status));
        }
        user.push('\n');
    }
    user
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::chrono::Utc;
    use ever_async_core::{ArtifactKind, UserRef};

    fn user(id: &str) -> UserRef {
        UserRef {
            id: id.to_string(),
            display_name: id.to_string(),
            is_bot: false,
        }
    }

    fn event(text: &str, links: Vec<String>, mentions: Vec<UserRef>) -> InboundEvent {
        InboundEvent {
            connection_id: None,
            tenant: ever_async_core::DEFAULT_TENANT.into(),
            channel: "slack".into(),
            workspace: "w".into(),
            conversation: "c".into(),
            message_id: "1".into(),
            thread_root: None,
            author: user("u1"),
            text: text.into(),
            links,
            mentions,
            is_edit: false,
            received_at: Utc::now(),
        }
    }

    #[test]
    fn classify_system_prompt_cites_the_charter_and_the_schema() {
        let charter = Charter {
            rules: vec!["Link the ticket.".to_string()],
        };
        let prompt = classify_system_prompt(&charter);
        assert!(prompt.contains("Link the ticket."));
        assert!(prompt.contains(CLASSIFY_SCHEMA));
        assert!(prompt.contains("STRICT JSON only"));
    }

    #[test]
    fn classify_user_prompt_states_placement_links_and_mentions() {
        let mut ev = event(
            "please review",
            vec!["https://example.com/pr/1".into()],
            vec![user("u2"), user("u3")],
        );
        ev.thread_root = Some("root".into());
        let prompt = classify_user_prompt(&ev);
        assert!(prompt.contains("a thread reply"));
        assert!(prompt.contains("1 link(s)"));
        assert!(prompt.contains("2 person/people tagged"));
        assert!(prompt.contains("please review"));

        let top = event("please review", vec![], vec![]);
        let prompt = classify_user_prompt(&top);
        assert!(prompt.contains("a top-level message"));
        assert!(prompt.contains("0 link(s)"));
    }

    #[test]
    fn rewrite_system_prompt_demands_a_bare_message() {
        let prompt = rewrite_system_prompt(&Charter::default());
        assert!(prompt.contains("Keep the author's voice"));
        assert!(prompt.contains("120 words"));
        assert!(prompt.contains("no surrounding quotes"));
    }

    #[test]
    fn rewrite_user_prompt_lists_context_items() {
        let ev = event("can someone review the PR?", vec![], vec![]);
        let items = vec![ContextItem {
            source: "github".into(),
            kind: ArtifactKind::PullRequest,
            title: "Add nudge buttons".into(),
            url: "https://github.com/ever-co/ever-async/pull/7".into(),
            status: "open, review requested".into(),
            snippet: String::new(),
            confidence: 0.8,
        }];
        let prompt = rewrite_user_prompt(&ev, &items);
        assert!(prompt.contains("can someone review the PR?"));
        assert!(prompt.contains("Add nudge buttons — https://github.com/ever-co/ever-async/pull/7"));
        assert!(prompt.contains("(open, review requested)"));

        let empty = rewrite_user_prompt(&ev, &[]);
        assert!(empty.contains("No resolved context items"));
    }
}
