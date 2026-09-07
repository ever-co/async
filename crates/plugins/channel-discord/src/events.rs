//! Ingress payload parsing: one Interaction JSON object → [`IngressOutcome`].
//!
//! Discord posts everything to a single Interactions endpoint and tags it with
//! a numeric `type`:
//!
//! | `type` | Meaning | Outcome |
//! | --- | --- | --- |
//! | 1 | `PING` — endpoint validation | [`IngressOutcome::Challenge`] carrying [`PONG`] |
//! | 2 | `APPLICATION_COMMAND` — a slash command | [`IngressOutcome::Command`] for `/async`, else `Ignored` |
//! | 3 | `MESSAGE_COMPONENT` — a button press | [`IngressOutcome::Interaction`] |
//! | 4, 5 | autocomplete, modal submit | `Ignored` — valid traffic we do not act on |
//!
//! Ordinary channel messages are NOT here and cannot be: Discord delivers them
//! over the Gateway websocket, never by webhook. See the crate docs.
//!
//! One decision is deliberately NOT made here: whether the signature is valid.
//! That happens before any of this runs.

use ever_async_core::{AsyncError, IngressOutcome, Interaction, Result, SlashCommand, UserRef};
use serde::Deserialize;

/// Exactly what Discord requires in answer to a `PING`. It refuses to save an
/// Interactions endpoint that replies with anything else, so this is a literal
/// rather than something serialized at runtime.
pub(crate) const PONG: &str = r#"{"type":1}"#;

/// The slash command Ever Async answers. Discord routes by name, so a bot with
/// other commands registered still only sees its own here.
const COMMAND_NAME: &str = "async";

/// Joins our `action_id` to its payload inside Discord's single `custom_id`
/// field. Split on the FIRST occurrence: an `action_id` never contains one,
/// a JSON payload usually does.
const CUSTOM_ID_SEPARATOR: char = ':';

const TYPE_PING: u8 = 1;
const TYPE_APPLICATION_COMMAND: u8 = 2;
const TYPE_MESSAGE_COMPONENT: u8 = 3;

/// Option types that name a branch instead of carrying a value.
const OPTION_SUB_COMMAND: u8 = 1;
const OPTION_SUB_COMMAND_GROUP: u8 = 2;

#[derive(Debug, Deserialize)]
struct Payload {
    #[serde(rename = "type")]
    kind: u8,
    /// Our own application id, echoed on every interaction — which is what
    /// lets the callback URL be derived without any stored state.
    #[serde(default)]
    application_id: String,
    /// Interaction token. A SECRET: it authorizes replies for 15 minutes and
    /// must never be logged or put in an error message.
    #[serde(default)]
    token: String,
    /// Absent when the interaction happened in a DM rather than a server.
    /// `Option` rather than a defaulted `String` throughout this struct:
    /// Discord sends JSON `null` for "not applicable", and serde's `default`
    /// only covers an ABSENT key — a null would fail the whole deserialize and
    /// turn a legitimate interaction into a rejected one.
    #[serde(default)]
    guild_id: Option<String>,
    #[serde(default)]
    channel_id: Option<String>,
    /// Newer payloads carry the full channel object as well.
    #[serde(default)]
    channel: Option<IdRef>,
    /// Present for interactions inside a server; carries the invoking user.
    #[serde(default)]
    member: Option<Member>,
    /// Present instead of `member` for interactions in a DM.
    #[serde(default)]
    user: Option<DiscordUser>,
    #[serde(default)]
    data: Option<Data>,
}

#[derive(Debug, Default, Deserialize)]
struct IdRef {
    #[serde(default)]
    id: String,
}

#[derive(Debug, Default, Deserialize)]
struct Member {
    #[serde(default)]
    user: Option<DiscordUser>,
}

#[derive(Debug, Default, Deserialize)]
struct DiscordUser {
    #[serde(default)]
    id: String,
    #[serde(default)]
    username: String,
    /// The display name Discord shows now; `username` is the legacy handle.
    /// Explicitly `null` for accounts that never set one — hence `Option`.
    #[serde(default)]
    global_name: Option<String>,
    #[serde(default)]
    bot: bool,
}

impl DiscordUser {
    /// Prefer the display name, fall back to the handle.
    fn display_name(&self) -> String {
        self.global_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.username)
            .to_string()
    }
}

#[derive(Debug, Default, Deserialize)]
struct Data {
    /// Command name, on `APPLICATION_COMMAND`.
    #[serde(default)]
    name: String,
    /// Button identity + payload, on `MESSAGE_COMPONENT`.
    #[serde(default)]
    custom_id: String,
    #[serde(default)]
    options: Vec<CommandOption>,
}

#[derive(Debug, Deserialize)]
struct CommandOption {
    #[serde(default)]
    name: String,
    #[serde(rename = "type", default)]
    kind: u8,
    #[serde(default)]
    value: Option<serde_json::Value>,
    #[serde(default)]
    options: Vec<CommandOption>,
}

/// Parse a (signature-verified) Interaction body.
///
/// `api_base` is needed because Discord — unlike Slack — does not hand us a
/// callback URL; it hands us the pieces to build one.
pub(crate) fn parse_interaction(body: &[u8], api_base: &str) -> Result<IngressOutcome> {
    let payload: Payload = serde_json::from_slice(body)
        .map_err(|e| AsyncError::Channel(format!("discord interaction: bad JSON: {e}")))?;

    match payload.kind {
        TYPE_PING => Ok(IngressOutcome::Challenge(PONG.to_string())),
        TYPE_APPLICATION_COMMAND => command_outcome(payload, api_base),
        TYPE_MESSAGE_COMPONENT => component_outcome(payload, api_base),
        other => {
            tracing::debug!(kind = other, "discord: ignoring interaction type");
            Ok(IngressOutcome::Ignored)
        }
    }
}

/// The callback URL for this interaction: Discord's followup webhook, whose
/// path embeds the interaction token.
///
/// This is the Discord analogue of Slack's `response_url`, and it is derived
/// from the payload rather than stored, so a restart never orphans a pending
/// button. `None` when either half is missing — a URL with an empty token
/// would 404 later instead of failing here.
fn callback_url(payload: &Payload, api_base: &str) -> Option<String> {
    if payload.application_id.is_empty() || payload.token.is_empty() {
        return None;
    }
    Some(format!(
        "{api_base}/webhooks/{}/{}",
        payload.application_id, payload.token
    ))
}

/// The invoking user, from `member.user` (in a server) or `user` (in a DM).
fn invoking_user(payload: &mut Payload) -> DiscordUser {
    payload
        .member
        .take()
        .and_then(|member| member.user)
        .or_else(|| payload.user.take())
        .unwrap_or_default()
}

/// The conversation id, from either shape of the payload.
fn conversation(payload: &Payload) -> String {
    if let Some(id) = payload.channel_id.as_deref().filter(|id| !id.is_empty()) {
        return id.to_string();
    }
    payload
        .channel
        .as_ref()
        .map(|channel| channel.id.clone())
        .unwrap_or_default()
}

/// The workspace id — Discord's guild. Empty in a DM, which has no guild.
fn workspace(payload: &Payload) -> String {
    payload.guild_id.clone().unwrap_or_default()
}

fn component_outcome(mut payload: Payload, api_base: &str) -> Result<IngressOutcome> {
    let response_url = callback_url(&payload, api_base);
    let data = payload.data.take().unwrap_or_default();
    if data.custom_id.is_empty() {
        tracing::debug!("discord: component interaction without a custom_id");
        return Ok(IngressOutcome::Ignored);
    }
    let (action_id, value) = split_custom_id(&data.custom_id);
    let conversation = conversation(&payload);
    let workspace = workspace(&payload);
    let user = invoking_user(&mut payload);

    Ok(IngressOutcome::Interaction(Interaction {
        connection_id: None,
        channel: "discord".to_string(),
        workspace,
        conversation,
        user: UserRef {
            id: user.id.clone(),
            display_name: user.display_name(),
            is_bot: user.bot,
        },
        action_id,
        value,
        response_url,
    }))
}

fn command_outcome(mut payload: Payload, api_base: &str) -> Result<IngressOutcome> {
    let response_url = callback_url(&payload, api_base);
    let data = payload.data.take().unwrap_or_default();
    if data.name != COMMAND_NAME {
        tracing::debug!(command = %data.name, "discord: ignoring another application's command");
        return Ok(IngressOutcome::Ignored);
    }
    let conversation = conversation(&payload);
    let workspace = workspace(&payload);
    let user = invoking_user(&mut payload);

    Ok(IngressOutcome::Command(SlashCommand {
        connection_id: None,
        channel: "discord".to_string(),
        workspace,
        conversation,
        user: UserRef {
            id: user.id.clone(),
            display_name: user.display_name(),
            is_bot: user.bot,
        },
        text: command_text(&data.options),
        response_url,
    }))
}

/// Flatten Discord's structured options back into the argument line the
/// pipeline parses ("sensitivity high").
///
/// Slack hands over one raw string; Discord hands over a tree. Both registered
/// shapes collapse to the same text:
/// - one string option (`/async args:"sensitivity high"`) → its value, and
/// - sub-commands (`/async sensitivity high`) → the branch names, then values.
///
/// An option's own name is dropped when it carries a value, because for the
/// single-string shape that name is a form label ("args"), not an argument.
fn command_text(options: &[CommandOption]) -> String {
    let mut parts = Vec::new();
    collect_options(options, &mut parts);
    parts.join(" ")
}

fn collect_options(options: &[CommandOption], parts: &mut Vec<String>) {
    for option in options {
        let names_a_branch =
            option.kind == OPTION_SUB_COMMAND || option.kind == OPTION_SUB_COMMAND_GROUP;
        if names_a_branch || option.value.is_none() {
            if !option.name.is_empty() {
                parts.push(option.name.clone());
            }
            collect_options(&option.options, parts);
            continue;
        }
        if let Some(value) = &option.value {
            let text = match value.as_str() {
                Some(text) => text.to_string(),
                // Numbers and booleans stringify; anything else is not an
                // argument shape `/async` understands and is skipped.
                None if value.is_number() || value.is_boolean() => value.to_string(),
                None => continue,
            };
            if !text.is_empty() {
                parts.push(text);
            }
        }
    }
}

/// Split a Discord `custom_id` back into our `(action_id, value)` pair.
///
/// Discord gives a button ONE opaque field — there is no separate `value` like
/// Slack's — so the pair travels joined by [`CUSTOM_ID_SEPARATOR`]. A
/// `custom_id` with no separator is a bare `action_id` carrying no payload
/// (our "Dismiss" button).
pub(crate) fn split_custom_id(custom_id: &str) -> (String, String) {
    match custom_id.split_once(CUSTOM_ID_SEPARATOR) {
        Some((action_id, value)) => (action_id.to_string(), value.to_string()),
        None => (custom_id.to_string(), String::new()),
    }
}

/// Join an `action_id` and its payload into a Discord `custom_id`.
///
/// The inverse of [`split_custom_id`]; the egress side caps the result at
/// Discord's 100-character limit.
pub(crate) fn join_custom_id(action_id: &str, value: &str) -> String {
    if value.is_empty() {
        return action_id.to_string();
    }
    format!("{action_id}{CUSTOM_ID_SEPARATOR}{value}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const API_BASE: &str = "https://discord.com/api/v10";

    #[test]
    fn ping_becomes_the_exact_pong_discord_demands() {
        let outcome = parse_interaction(br#"{"type":1,"id":"1","token":"t"}"#, API_BASE).unwrap();
        match outcome {
            IngressOutcome::Challenge(body) => {
                assert_eq!(body, r#"{"type":1}"#);
                // Byte-for-byte, and parseable as the object Discord expects.
                let json: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(json["type"], 1);
            }
            other => panic!("expected Challenge, got {other:?}"),
        }
    }

    const BUTTON_PRESS: &[u8] = br#"{
        "type": 3,
        "id": "846462639134605312",
        "application_id": "290926444748734465",
        "token": "unique-interaction-token",
        "guild_id": "290926798626357250",
        "channel_id": "345626669114982402",
        "member": {
            "user": {
                "id": "53908232506183680",
                "username": "steve",
                "global_name": "Steve",
                "bot": false
            }
        },
        "data": {
            "component_type": 2,
            "custom_id": "post_rewrite:{\"t\":\"1122\",\"r\":\"with context\"}"
        },
        "message": {"id": "1122"}
    }"#;

    #[test]
    fn a_button_press_becomes_an_interaction() {
        match parse_interaction(BUTTON_PRESS, API_BASE).unwrap() {
            IngressOutcome::Interaction(interaction) => {
                assert_eq!(interaction.channel, "discord");
                assert_eq!(interaction.workspace, "290926798626357250");
                assert_eq!(interaction.conversation, "345626669114982402");
                assert_eq!(interaction.user.id, "53908232506183680");
                assert_eq!(interaction.user.display_name, "Steve");
                assert!(!interaction.user.is_bot);
                assert_eq!(interaction.action_id, "post_rewrite");
                // The payload survives the round trip through `custom_id`,
                // colons and all — this is what the pipeline decodes.
                assert_eq!(interaction.value, r#"{"t":"1122","r":"with context"}"#);
                assert_eq!(
                    interaction.response_url.as_deref(),
                    Some("https://discord.com/api/v10/webhooks/290926444748734465/unique-interaction-token")
                );
            }
            other => panic!("expected Interaction, got {other:?}"),
        }
    }

    #[test]
    fn a_payload_less_button_carries_an_empty_value() {
        let body = br#"{
            "type": 3,
            "application_id": "1",
            "token": "t",
            "channel_id": "C1",
            "user": {"id": "U1", "username": "steve"},
            "data": {"custom_id": "dismiss"}
        }"#;
        match parse_interaction(body, API_BASE).unwrap() {
            IngressOutcome::Interaction(interaction) => {
                assert_eq!(interaction.action_id, "dismiss");
                assert_eq!(interaction.value, "");
                // A DM has no guild, and the user arrives outside `member`.
                assert_eq!(interaction.workspace, "");
                assert_eq!(interaction.user.id, "U1");
                assert_eq!(interaction.user.display_name, "steve");
            }
            other => panic!("expected Interaction, got {other:?}"),
        }
    }

    #[test]
    fn async_slash_command_becomes_a_command_with_flattened_arguments() {
        let body = br#"{
            "type": 2,
            "application_id": "290926444748734465",
            "token": "tok",
            "guild_id": "G1",
            "channel_id": "C1",
            "member": {"user": {"id": "U1", "username": "steve", "global_name": "Steve"}},
            "data": {
                "id": "9",
                "name": "async",
                "type": 1,
                "options": [{"name": "args", "type": 3, "value": "sensitivity high"}]
            }
        }"#;
        match parse_interaction(body, API_BASE).unwrap() {
            IngressOutcome::Command(command) => {
                assert_eq!(command.channel, "discord");
                assert_eq!(command.workspace, "G1");
                assert_eq!(command.conversation, "C1");
                assert_eq!(command.user.id, "U1");
                assert_eq!(command.user.display_name, "Steve");
                // Exactly what `/async` on Slack would have sent.
                assert_eq!(command.text, "sensitivity high");
                assert_eq!(
                    command.response_url.as_deref(),
                    Some("https://discord.com/api/v10/webhooks/290926444748734465/tok")
                );
            }
            other => panic!("expected Command, got {other:?}"),
        }
    }

    #[test]
    fn sub_commands_flatten_to_the_same_argument_line() {
        let body = br#"{
            "type": 2,
            "application_id": "1",
            "token": "t",
            "channel_id": "C1",
            "user": {"id": "U1"},
            "data": {
                "name": "async",
                "options": [{
                    "name": "sensitivity",
                    "type": 1,
                    "options": [{"name": "level", "type": 3, "value": "high"}]
                }]
            }
        }"#;
        match parse_interaction(body, API_BASE).unwrap() {
            IngressOutcome::Command(command) => assert_eq!(command.text, "sensitivity high"),
            other => panic!("expected Command, got {other:?}"),
        }
    }

    #[test]
    fn a_bare_async_carries_no_arguments() {
        let body = br#"{
            "type": 2, "application_id": "1", "token": "t", "channel_id": "C1",
            "user": {"id": "U1"}, "data": {"name": "async"}
        }"#;
        match parse_interaction(body, API_BASE).unwrap() {
            // The empty argument line is what the pipeline reads as "status".
            IngressOutcome::Command(command) => assert_eq!(command.text, ""),
            other => panic!("expected Command, got {other:?}"),
        }
    }

    #[test]
    fn another_applications_command_is_ignored() {
        let body = br#"{
            "type": 2, "application_id": "1", "token": "t", "channel_id": "C1",
            "user": {"id": "U1"}, "data": {"name": "weather"}
        }"#;
        assert!(matches!(
            parse_interaction(body, API_BASE).unwrap(),
            IngressOutcome::Ignored
        ));
    }

    #[test]
    fn autocomplete_and_modal_submits_are_ignored() {
        for kind in [4, 5] {
            let body = format!(r#"{{"type":{kind},"application_id":"1","token":"t"}}"#);
            assert!(matches!(
                parse_interaction(body.as_bytes(), API_BASE).unwrap(),
                IngressOutcome::Ignored
            ));
        }
    }

    #[test]
    fn a_non_json_body_is_a_channel_error() {
        let err = parse_interaction(b"not json", API_BASE).unwrap_err();
        assert!(matches!(err, AsyncError::Channel(_)), "{err:?}");
    }

    #[test]
    fn custom_id_round_trips_through_join_and_split() {
        let value = r#"{"t":"1122","r":"a: b: c"}"#;
        let joined = join_custom_id("post_rewrite", value);
        let (action_id, decoded) = split_custom_id(&joined);
        assert_eq!(action_id, "post_rewrite");
        // Split on the FIRST colon only: the payload's own colons survive.
        assert_eq!(decoded, value);

        assert_eq!(join_custom_id("dismiss", ""), "dismiss");
        assert_eq!(
            split_custom_id("dismiss"),
            ("dismiss".to_string(), String::new())
        );
    }
}
