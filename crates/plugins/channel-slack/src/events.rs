//! Ingress payload parsing: Events API JSON → [`IngressOutcome`], and
//! form-encoded slash commands → [`SlashCommand`].
//!
//! Only plain user messages (no subtype) and `message_changed` edits become
//! [`InboundEvent`]s; every bot-authored or otherwise-subtyped message is
//! `Ignored` — valid traffic the pipeline must not act on.

use std::collections::HashMap;

use ever_async_core::chrono::Utc;
use ever_async_core::{AsyncError, InboundEvent, IngressOutcome, Result, SlashCommand, UserRef};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct Envelope {
    #[serde(rename = "type")]
    kind: String,
    challenge: Option<String>,
    team_id: Option<String>,
    event: Option<MessageEvent>,
}

#[derive(Debug, Deserialize)]
struct MessageEvent {
    #[serde(rename = "type", default)]
    kind: String,
    subtype: Option<String>,
    channel: Option<String>,
    user: Option<String>,
    text: Option<String>,
    ts: Option<String>,
    thread_ts: Option<String>,
    bot_id: Option<String>,
    bot_profile: Option<serde_json::Value>,
    /// Present on `message_changed`: the edited message, whose `ts` is the
    /// ORIGINAL message id (the outer `ts` is the edit event's own stamp).
    message: Option<Box<MessageEvent>>,
}

/// Parse a (signature-verified) Events API body.
pub(crate) fn parse_events(body: &[u8]) -> Result<IngressOutcome> {
    let envelope: Envelope = serde_json::from_slice(body)
        .map_err(|e| AsyncError::Channel(format!("slack events: bad JSON: {e}")))?;
    match envelope.kind.as_str() {
        "url_verification" => {
            let challenge = envelope.challenge.ok_or_else(|| {
                AsyncError::Channel("slack events: url_verification without challenge".into())
            })?;
            Ok(IngressOutcome::Challenge(challenge))
        }
        "event_callback" => {
            let workspace = envelope.team_id.unwrap_or_default();
            match envelope.event {
                Some(event) if event.kind == "message" => normalize_message(workspace, event),
                _ => Ok(IngressOutcome::Ignored),
            }
        }
        _ => Ok(IngressOutcome::Ignored),
    }
}

fn is_bot_authored(event: &MessageEvent) -> bool {
    event.bot_id.is_some() || event.bot_profile.is_some()
}

fn normalize_message(workspace: String, mut event: MessageEvent) -> Result<IngressOutcome> {
    if is_bot_authored(&event) {
        return Ok(IngressOutcome::Ignored);
    }
    // The conversation always lives on the outer event, even for edits.
    let conversation = match event.channel.take() {
        Some(c) if !c.is_empty() => c,
        _ => return Ok(IngressOutcome::Ignored),
    };
    let subtype = event.subtype.take();
    let (source, is_edit) = match subtype.as_deref() {
        None => (event, false),
        Some("message_changed") => match event.message.take() {
            Some(inner) if !is_bot_authored(&inner) => (*inner, true),
            _ => return Ok(IngressOutcome::Ignored),
        },
        // joins, topic changes, file comments, deletions, ...
        Some(_) => return Ok(IngressOutcome::Ignored),
    };
    let message_id = match source.ts {
        Some(ref ts) if !ts.is_empty() => ts.clone(),
        _ => return Ok(IngressOutcome::Ignored),
    };
    // `thread_ts == ts` marks a thread ROOT, not a reply.
    let thread_root = source.thread_ts.clone().filter(|root| *root != message_id);
    let (text, links, mentions) = flatten_text(source.text.as_deref().unwrap_or(""));
    let author = UserRef {
        id: source.user.clone().unwrap_or_default(),
        display_name: String::new(),
        is_bot: false,
    };
    Ok(IngressOutcome::Events(vec![InboundEvent {
        channel: "slack".to_string(),
        workspace,
        conversation,
        message_id,
        thread_root,
        author,
        text,
        links,
        mentions,
        is_edit,
        received_at: Utc::now(),
    }]))
}

/// Walk Slack mrkdwn `<...>` tokens: collect links from `<url>`/`<url|label>`
/// (replacing the token with the url/label in the text — the ONLY rewrite we
/// do) and mentions from `<@U...>`/`<@W...>`; everything else stays verbatim.
fn flatten_text(raw: &str) -> (String, Vec<String>, Vec<UserRef>) {
    let mut text = String::with_capacity(raw.len());
    let mut links = Vec::new();
    let mut mentions = Vec::new();
    let mut rest = raw;
    while let Some(lt) = rest.find('<') {
        text.push_str(&rest[..lt]);
        let tail = &rest[lt..];
        let Some(gt) = tail.find('>') else {
            // Unterminated '<': not a token, keep verbatim.
            text.push_str(tail);
            rest = "";
            break;
        };
        let token = &tail[1..gt];
        if let Some(mention) = token.strip_prefix('@') {
            let (id, label) = split_label(mention);
            if id.starts_with('U') || id.starts_with('W') {
                mentions.push(UserRef {
                    id: id.to_string(),
                    display_name: label.unwrap_or("").to_string(),
                    is_bot: false,
                });
            }
            text.push_str(&tail[..=gt]);
        } else if token.starts_with("http://") || token.starts_with("https://") {
            let (url, label) = split_label(token);
            links.push(url.to_string());
            text.push_str(label.unwrap_or(url));
        } else {
            // Channel refs, special commands (<#C...>, <!here>): untouched.
            text.push_str(&tail[..=gt]);
        }
        rest = &tail[gt + 1..];
    }
    text.push_str(rest);
    (text, links, mentions)
}

fn split_label(token: &str) -> (&str, Option<&str>) {
    match token.split_once('|') {
        Some((head, label)) => (head, Some(label)),
        None => (token, None),
    }
}

/// Parse a (signature-verified) `application/x-www-form-urlencoded` slash
/// command body.
pub(crate) fn parse_command(body: &[u8]) -> Result<IngressOutcome> {
    let raw = std::str::from_utf8(body)
        .map_err(|_| AsyncError::Channel("slack command: body is not UTF-8".into()))?;
    let mut fields: HashMap<String, String> = HashMap::new();
    for pair in raw.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        fields.insert(form_decode(key)?, form_decode(value)?);
    }
    for required in ["team_id", "channel_id", "user_id"] {
        if fields.get(required).map(String::is_empty).unwrap_or(true) {
            return Err(AsyncError::Channel(format!(
                "slack command: missing {required}"
            )));
        }
    }
    let get = |key: &str| fields.get(key).cloned().unwrap_or_default();
    Ok(IngressOutcome::Command(SlashCommand {
        channel: "slack".to_string(),
        workspace: get("team_id"),
        conversation: get("channel_id"),
        user: UserRef {
            id: get("user_id"),
            display_name: get("user_name"),
            is_bot: false,
        },
        text: get("text"),
        response_url: fields
            .get("response_url")
            .filter(|url| !url.is_empty())
            .cloned(),
    }))
}

/// Form decoding: '+' means space, THEN percent-decode (so `%2B` survives).
fn form_decode(component: &str) -> Result<String> {
    let spaced = component.replace('+', " ");
    urlencoding::decode(&spaced)
        .map(|decoded| decoded.into_owned())
        .map_err(|e| AsyncError::Channel(format!("slack command: bad encoding: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_url_verification_challenge() {
        let body = br#"{"token":"t","type":"url_verification","challenge":"3eZbrw1aB"}"#;
        match parse_events(body).unwrap() {
            IngressOutcome::Challenge(c) => assert_eq!(c, "3eZbrw1aB"),
            other => panic!("expected Challenge, got {other:?}"),
        }
    }

    #[test]
    fn normalizes_a_thread_reply_with_links_and_mentions() {
        let body = br#"{
            "type": "event_callback",
            "team_id": "T024BE7LD",
            "event": {
                "type": "message",
                "channel": "C0123456",
                "user": "U061F7AUR",
                "text": "review <https://github.com/ever-co/pull/1|the PR> cc <@U024BE7LH> and <https://ever.co>",
                "ts": "1355517523.000005",
                "thread_ts": "1355517500.000001"
            }
        }"#;
        let event = match parse_events(body).unwrap() {
            IngressOutcome::Events(mut events) => {
                assert_eq!(events.len(), 1);
                events.remove(0)
            }
            other => panic!("expected Events, got {other:?}"),
        };
        assert_eq!(event.channel, "slack");
        assert_eq!(event.workspace, "T024BE7LD");
        assert_eq!(event.conversation, "C0123456");
        assert_eq!(event.message_id, "1355517523.000005");
        assert_eq!(event.thread_root.as_deref(), Some("1355517500.000001"));
        assert_eq!(event.author.id, "U061F7AUR");
        assert!(!event.author.is_bot);
        assert!(!event.is_edit);
        assert_eq!(
            event.links,
            vec![
                "https://github.com/ever-co/pull/1".to_string(),
                "https://ever.co".to_string()
            ]
        );
        assert_eq!(event.mentions.len(), 1);
        assert_eq!(event.mentions[0].id, "U024BE7LH");
        assert_eq!(
            event.text,
            "review the PR cc <@U024BE7LH> and https://ever.co"
        );
    }

    #[test]
    fn thread_ts_equal_to_ts_is_a_root_not_a_reply() {
        let body = br#"{
            "type": "event_callback",
            "team_id": "T1",
            "event": {"type":"message","channel":"C1","user":"U1","text":"hi",
                      "ts":"1.000","thread_ts":"1.000"}
        }"#;
        match parse_events(body).unwrap() {
            IngressOutcome::Events(events) => assert!(events[0].thread_root.is_none()),
            other => panic!("expected Events, got {other:?}"),
        }
    }

    #[test]
    fn skips_bot_messages_and_unsupported_subtypes() {
        let bot = br#"{
            "type": "event_callback",
            "team_id": "T1",
            "event": {"type":"message","channel":"C1","bot_id":"B1","text":"beep","ts":"1.0"}
        }"#;
        assert!(matches!(
            parse_events(bot).unwrap(),
            IngressOutcome::Ignored
        ));
        let join = br#"{
            "type": "event_callback",
            "team_id": "T1",
            "event": {"type":"message","subtype":"channel_join","channel":"C1",
                      "user":"U1","text":"joined","ts":"1.0"}
        }"#;
        assert!(matches!(
            parse_events(join).unwrap(),
            IngressOutcome::Ignored
        ));
    }

    #[test]
    fn message_changed_maps_to_an_edit_of_the_original() {
        let body = br#"{
            "type": "event_callback",
            "team_id": "T024BE7LD",
            "event": {
                "type": "message",
                "subtype": "message_changed",
                "channel": "C0123456",
                "ts": "1355517528.000010",
                "message": {
                    "type": "message",
                    "user": "U061F7AUR",
                    "text": "now with a link <https://x.test/a>",
                    "ts": "1355517523.000005"
                }
            }
        }"#;
        let event = match parse_events(body).unwrap() {
            IngressOutcome::Events(mut events) => events.remove(0),
            other => panic!("expected Events, got {other:?}"),
        };
        assert!(event.is_edit);
        assert_eq!(event.message_id, "1355517523.000005");
        assert_eq!(event.conversation, "C0123456");
        assert_eq!(event.text, "now with a link https://x.test/a");
        assert_eq!(event.links, vec!["https://x.test/a".to_string()]);
    }

    #[test]
    fn parses_a_form_encoded_slash_command() {
        let body: &[u8] = b"token=g97ATvDx&team_id=T0001&team_domain=example\
            &channel_id=C2147483705&channel_name=test&user_id=U2147483697&user_name=Steve\
            &command=%2Fasync&text=sensitivity+high\
            &response_url=https%3A%2F%2Fhooks.slack.com%2Fcommands%2F1234%2F5678";
        let command = match parse_command(body).unwrap() {
            IngressOutcome::Command(command) => command,
            other => panic!("expected Command, got {other:?}"),
        };
        assert_eq!(command.channel, "slack");
        assert_eq!(command.workspace, "T0001");
        assert_eq!(command.conversation, "C2147483705");
        assert_eq!(command.user.id, "U2147483697");
        assert_eq!(command.user.display_name, "Steve");
        assert_eq!(command.text, "sensitivity high");
        assert_eq!(
            command.response_url.as_deref(),
            Some("https://hooks.slack.com/commands/1234/5678")
        );
    }

    #[test]
    fn command_missing_ids_is_an_error() {
        let err = parse_command(b"text=hello").unwrap_err();
        assert!(matches!(err, AsyncError::Channel(_)));
    }
}
