//! Ingress payload parsing: Events API JSON → [`IngressOutcome`],
//! form-encoded slash commands → [`SlashCommand`], and form-encoded Block Kit
//! interactivity → [`Interaction`].
//!
//! Only plain user messages (no subtype) and `message_changed` edits become
//! [`InboundEvent`]s; every bot-authored or otherwise-subtyped message is
//! `Ignored` — valid traffic the pipeline must not act on.
//!
//! Two decisions are deliberately NOT made here: whether a
//! `member_joined_channel` event is about our own bot user (that needs the id
//! `auth.test` returns — see [`join_outcome`]), and whether a signature is
//! valid (that happens before any of this runs).

use std::collections::HashMap;

use ever_async_core::chrono::Utc;
use ever_async_core::{
    AsyncError, ChannelJoin, InboundEvent, IngressOutcome, Interaction, Result, SlashCommand,
    UserRef, DEFAULT_TENANT,
};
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
        connection_id: None,
        // A webhook carries a Slack team id, not a customer: the pipeline
        // resolves the real tenant from the workspace binding and overwrites
        // this. Naming the default here keeps a self-hosted install correct
        // even if the event never reaches the pipeline.
        tenant: DEFAULT_TENANT.to_string(),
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
    let fields = form_fields(body, "slack command")?;
    for required in ["team_id", "channel_id", "user_id"] {
        if fields.get(required).map(String::is_empty).unwrap_or(true) {
            return Err(AsyncError::Channel(format!(
                "slack command: missing {required}"
            )));
        }
    }
    let get = |key: &str| fields.get(key).cloned().unwrap_or_default();
    Ok(IngressOutcome::Command(SlashCommand {
        connection_id: None,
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

/// Split an `application/x-www-form-urlencoded` body into decoded fields.
/// `what` names the caller so errors stay attributable ("slack command").
fn form_fields(body: &[u8], what: &str) -> Result<HashMap<String, String>> {
    let raw = std::str::from_utf8(body)
        .map_err(|_| AsyncError::Channel(format!("{what}: body is not UTF-8")))?;
    let mut fields: HashMap<String, String> = HashMap::new();
    for pair in raw.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        fields.insert(form_decode(key, what)?, form_decode(value, what)?);
    }
    Ok(fields)
}

/// Form decoding: '+' means space, THEN percent-decode (so `%2B` survives).
fn form_decode(component: &str, what: &str) -> Result<String> {
    let spaced = component.replace('+', " ");
    urlencoding::decode(&spaced)
        .map(|decoded| decoded.into_owned())
        .map_err(|e| AsyncError::Channel(format!("{what}: bad encoding: {e}")))
}

// ─── Block Kit interactivity ────────────────────────────────────────────

/// The JSON Slack sends inside the form field `payload` when an interactive
/// component is used. Only `block_actions` (a button press) concerns us.
#[derive(Debug, Deserialize)]
struct InteractionPayload {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    actions: Vec<InteractionAction>,
    user: Option<InteractionUser>,
    channel: Option<IdRef>,
    team: Option<IdRef>,
    response_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct InteractionAction {
    #[serde(default)]
    action_id: String,
    /// Absent for buttons carrying no payload (our "Dismiss").
    #[serde(default)]
    value: String,
}

#[derive(Debug, Default, Deserialize)]
struct InteractionUser {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    username: String,
}

impl InteractionUser {
    /// Slack fills `name` on some payload versions and `username` on others.
    fn display_name(&self) -> String {
        if self.name.is_empty() {
            self.username.clone()
        } else {
            self.name.clone()
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct IdRef {
    #[serde(default)]
    id: String,
}

/// Parse a (signature-verified) interactivity request body.
///
/// The transport is form-encoded with a single `payload` field holding JSON —
/// which is why the signature is checked over the RAW body, before any of
/// this decoding happens. Payload types other than `block_actions` (view
/// submissions, shortcuts, select menus) are valid traffic we do not act on.
pub(crate) fn parse_interaction(body: &[u8]) -> Result<IngressOutcome> {
    let fields = form_fields(body, "slack interaction")?;
    let raw = fields
        .get("payload")
        .filter(|payload| !payload.is_empty())
        .ok_or_else(|| AsyncError::Channel("slack interaction: missing payload field".into()))?;
    let payload: InteractionPayload = serde_json::from_str(raw)
        .map_err(|e| AsyncError::Channel(format!("slack interaction: bad payload JSON: {e}")))?;
    if payload.kind != "block_actions" {
        return Ok(IngressOutcome::Ignored);
    }
    // Slack sends one entry per component used; a button press is always one.
    let Some(action) = payload.actions.into_iter().next() else {
        return Ok(IngressOutcome::Ignored);
    };
    let user = payload.user.unwrap_or_default();
    Ok(IngressOutcome::Interaction(Interaction {
        connection_id: None,
        channel: "slack".to_string(),
        workspace: payload.team.unwrap_or_default().id,
        conversation: payload.channel.unwrap_or_default().id,
        user: UserRef {
            id: user.id.clone(),
            display_name: user.display_name(),
            is_bot: false,
        },
        action_id: action.action_id,
        value: action.value,
        response_url: payload.response_url.filter(|url| !url.is_empty()),
    }))
}

// ─── Channel joins ──────────────────────────────────────────────────────

/// A `member_joined_channel` event, before we know whether the member is us.
#[derive(Debug, Clone)]
pub(crate) struct MemberJoined {
    pub workspace: String,
    pub conversation: String,
    /// Platform id of the member who joined.
    pub user: String,
    /// Slack marks app members with `bot_id`; the fallback signal used when
    /// our own user id could not be resolved.
    pub has_bot_id: bool,
}

/// Pick a `member_joined_channel` event out of a (signature-verified) Events
/// API body. `Ok(None)` for every other body, including malformed-but-parsable
/// ones — the caller has already tried the message path.
pub(crate) fn parse_member_joined(body: &[u8]) -> Result<Option<MemberJoined>> {
    let envelope: Envelope = serde_json::from_slice(body)
        .map_err(|e| AsyncError::Channel(format!("slack events: bad JSON: {e}")))?;
    if envelope.kind != "event_callback" {
        return Ok(None);
    }
    let Some(event) = envelope.event else {
        return Ok(None);
    };
    if event.kind != "member_joined_channel" {
        return Ok(None);
    }
    let (Some(conversation), Some(user)) = (event.channel, event.user) else {
        return Ok(None);
    };
    if conversation.is_empty() || user.is_empty() {
        return Ok(None);
    }
    Ok(Some(MemberJoined {
        workspace: envelope.team_id.unwrap_or_default(),
        conversation,
        user,
        has_bot_id: event.bot_id.is_some(),
    }))
}

/// Decide whether a join is OURS — the only join Ever Async answers, because
/// the answer is the charter and nobody wants it re-posted per human arrival.
///
/// `bot_user_id` is `None` only when `auth.test` could not be reached; the
/// `bot_id` marker is then the best signal left, and it over-matches (any app
/// joining looks like us) rather than going silent.
pub(crate) fn join_outcome(join: &MemberJoined, bot_user_id: Option<&str>) -> IngressOutcome {
    let ours = match bot_user_id {
        Some(id) => join.user == id,
        None => join.has_bot_id,
    };
    if !ours {
        return IngressOutcome::Ignored;
    }
    IngressOutcome::Joined(ChannelJoin {
        connection_id: None,
        channel: "slack".to_string(),
        workspace: join.workspace.clone(),
        conversation: join.conversation.clone(),
    })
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

    /// Slack's real shape: one form field, url-encoded JSON.
    fn interaction_body(payload: &str) -> Vec<u8> {
        format!("payload={}", urlencoding::encode(payload)).into_bytes()
    }

    #[test]
    fn parses_a_block_actions_button_press() {
        let payload = r#"{
            "type": "block_actions",
            "user": {"id":"U061F7AUR","username":"steve","name":"steve"},
            "team": {"id":"T024BE7LD","domain":"ever"},
            "channel": {"id":"C0123456","name":"general"},
            "response_url": "https://hooks.slack.com/actions/T024BE7LD/1234/abcd",
            "actions": [{
                "type": "button",
                "action_id": "post_rewrite",
                "value": "{\"t\":\"1355517523.000005\",\"r\":\"with context\"}"
            }]
        }"#;
        let interaction = match parse_interaction(&interaction_body(payload)).unwrap() {
            IngressOutcome::Interaction(interaction) => interaction,
            other => panic!("expected Interaction, got {other:?}"),
        };
        assert_eq!(interaction.channel, "slack");
        assert_eq!(interaction.workspace, "T024BE7LD");
        assert_eq!(interaction.conversation, "C0123456");
        assert_eq!(interaction.user.id, "U061F7AUR");
        assert_eq!(interaction.user.display_name, "steve");
        assert!(!interaction.user.is_bot);
        assert_eq!(interaction.action_id, "post_rewrite");
        assert_eq!(
            interaction.value,
            r#"{"t":"1355517523.000005","r":"with context"}"#
        );
        assert_eq!(
            interaction.response_url.as_deref(),
            Some("https://hooks.slack.com/actions/T024BE7LD/1234/abcd")
        );
    }

    #[test]
    fn non_block_actions_payloads_are_ignored_and_a_missing_one_errors() {
        let submission = interaction_body(r#"{"type":"view_submission","user":{"id":"U1"}}"#);
        assert!(matches!(
            parse_interaction(&submission).unwrap(),
            IngressOutcome::Ignored
        ));
        let empty = interaction_body(r#"{"type":"block_actions","actions":[]}"#);
        assert!(matches!(
            parse_interaction(&empty).unwrap(),
            IngressOutcome::Ignored
        ));
        let err = parse_interaction(b"token=abc").unwrap_err();
        assert!(matches!(err, AsyncError::Channel(_)));
    }

    const JOIN_EVENT: &[u8] = br#"{
        "type": "event_callback",
        "team_id": "T024BE7LD",
        "event": {
            "type": "member_joined_channel",
            "user": "U0BOTSELF",
            "channel": "C0123456",
            "channel_type": "C",
            "inviter": "U061F7AUR"
        }
    }"#;

    #[test]
    fn member_joined_channel_is_ours_only_for_our_own_user_id() {
        let join = parse_member_joined(JOIN_EVENT).unwrap().expect("a join");
        assert_eq!(join.workspace, "T024BE7LD");
        assert_eq!(join.conversation, "C0123456");
        assert_eq!(join.user, "U0BOTSELF");
        assert!(!join.has_bot_id);

        match join_outcome(&join, Some("U0BOTSELF")) {
            IngressOutcome::Joined(joined) => {
                assert_eq!(joined.channel, "slack");
                assert_eq!(joined.workspace, "T024BE7LD");
                assert_eq!(joined.conversation, "C0123456");
            }
            other => panic!("expected Joined, got {other:?}"),
        }
        // A human joining the channel is not our concern.
        assert!(matches!(
            join_outcome(&join, Some("U9OTHERBOT")),
            IngressOutcome::Ignored
        ));
    }

    #[test]
    fn a_human_join_maps_to_ignored_on_both_paths() {
        let human = br#"{
            "type": "event_callback",
            "team_id": "T1",
            "event": {"type":"member_joined_channel","user":"U061F7AUR","channel":"C1"}
        }"#;
        let join = parse_member_joined(human).unwrap().expect("a join");
        assert!(!join.has_bot_id);
        // Unresolved bot id: only an app-marked join is taken as ours.
        assert!(matches!(join_outcome(&join, None), IngressOutcome::Ignored));
        assert!(matches!(
            join_outcome(&join, Some("U0BOTSELF")),
            IngressOutcome::Ignored
        ));
        // The message path never sees joins as messages.
        assert!(matches!(
            parse_events(human).unwrap(),
            IngressOutcome::Ignored
        ));
    }

    #[test]
    fn bot_id_is_the_fallback_when_our_user_id_is_unknown() {
        let app_join = br#"{
            "type": "event_callback",
            "team_id": "T1",
            "event": {"type":"member_joined_channel","user":"U0BOTSELF","channel":"C1","bot_id":"B1"}
        }"#;
        let join = parse_member_joined(app_join).unwrap().expect("a join");
        assert!(join.has_bot_id);
        assert!(matches!(
            join_outcome(&join, None),
            IngressOutcome::Joined(_)
        ));
    }

    #[test]
    fn ordinary_messages_are_not_joins() {
        let message = br#"{
            "type": "event_callback",
            "team_id": "T1",
            "event": {"type":"message","channel":"C1","user":"U1","text":"hi","ts":"1.0"}
        }"#;
        assert!(parse_member_joined(message).unwrap().is_none());
    }
}
