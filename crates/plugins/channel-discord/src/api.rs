//! Discord egress: REST calls with `Authorization: Bot <token>`, plus the one
//! endpoint that is not a bot call — the interaction followup webhook.
//!
//! Discord signals failure honestly with a non-2xx status and a JSON body
//! (`{"message": "...", "code": 50035}`), so unlike Slack there is no "HTTP 200
//! means nothing" envelope to unwrap — the status is the status.
//!
//! ## Why a private nudge becomes a DM
//!
//! Discord has no "post an ephemeral message into a channel" endpoint.
//! Ephemeral exists ONLY as an interaction response: it needs the id and token
//! of an interaction the user just triggered, and [`ChannelAction::Ephemeral`]
//! carries neither (it names a conversation and a user, which is all Slack
//! needs). So an unprompted private nudge goes out as a **direct message** —
//! private by construction, which is the invariant that actually matters:
//! Ever Async never corrects anyone in public. [`ephemeral_data`] still builds
//! the canonical `flags: 64` shape, because that is what the same nudge must
//! look like the moment it IS an interaction response.

use ever_async_core::{AsyncError, ButtonStyle, ChannelAction, MessageButton, Result};
use reqwest::Method;
use serde_json::{json, Map, Value};

use crate::events::join_custom_id;
use crate::DiscordChannel;

/// EPHEMERAL (`1 << 6`): "this message is only visible to the user who invoked
/// the Interaction". Discord honours it on an interaction callback or followup
/// and nowhere else.
const FLAG_EPHEMERAL: u64 = 1 << 6;

/// Discord rejects a message whose `content` exceeds 2000 characters.
const MAX_CONTENT: usize = 2000;
/// Hard cap on a `custom_id`. Ours has to carry both the `action_id` and its
/// payload, so this is the limit that decides whether a nudge keeps buttons.
const MAX_CUSTOM_ID: usize = 100;
/// Hard cap on a button label.
const MAX_LABEL: usize = 80;
/// Buttons Discord allows in one action row.
const MAX_ROW_BUTTONS: usize = 5;
/// Component type of an action row.
const COMPONENT_ACTION_ROW: u64 = 1;
/// Component type of a button.
const COMPONENT_BUTTON: u64 = 2;

/// Failure text kept out of an error message beyond this length.
const MAX_REASON_CHARS: usize = 120;

impl DiscordChannel {
    /// One REST call authorized by the bot token.
    ///
    /// `path` is rooted at the API base ("/users/@me"). The decoded body comes
    /// back on success; a body that is empty (204) decodes as `Null`.
    pub(crate) async fn call(
        &self,
        method: Method,
        path: &str,
        payload: Option<Value>,
    ) -> Result<Value> {
        let url = format!("{}{path}", self.api_base);
        let mut request = self
            .http
            .request(method, &url)
            // Discord's bot scheme: the "Bot " prefix is mandatory, and the
            // token itself never leaves this line.
            .header("authorization", format!("Bot {}", self.bot_token));
        if let Some(payload) = payload {
            request = request.json(&payload);
        }
        let response = request
            .send()
            .await
            .map_err(|e| AsyncError::Http(format!("discord {path}: {e}")))?;

        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|e| AsyncError::Http(format!("discord {path}: read reply: {e}")))?;

        if !status.is_success() {
            let reason = failure_reason(&body);
            tracing::warn!(%status, path, reason, "discord API call failed");
            return Err(AsyncError::Channel(format!(
                "discord {path}: HTTP {status}: {reason}"
            )));
        }
        if body.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&body)
            .map_err(|e| AsyncError::Channel(format!("discord {path}: decode body: {e}")))
    }

    /// PATCH the original interaction response through its followup webhook.
    ///
    /// Not a bot call: the interaction token embedded in the URL is the entire
    /// authorization, so no bot token is attached. Because that token is a
    /// secret, the URL never reaches a log or an error message — `reqwest`
    /// errors are stripped of it with `without_url`.
    pub(crate) async fn edit_original(&self, response_url: &str, payload: Value) -> Result<()> {
        let url = format!("{}/messages/@original", response_url.trim_end_matches('/'));
        let response = self
            .http
            .patch(&url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| {
                AsyncError::Http(format!("discord interaction edit: {}", e.without_url()))
            })?;

        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let reason = match response.text().await {
            Ok(body) => failure_reason(&body),
            Err(_) => String::new(),
        };
        tracing::warn!(%status, reason, "discord interaction edit failed");
        Err(AsyncError::Channel(format!(
            "discord interaction edit: HTTP {status}: {reason}"
        )))
    }

    /// Open (or reuse) the DM channel with `user` and post `payload` there.
    ///
    /// `POST /users/@me/channels` is idempotent — Discord returns the existing
    /// DM channel rather than creating a second one.
    async fn direct_message(&self, user: &str, payload: Value) -> Result<()> {
        let opened = self
            .call(
                Method::POST,
                "/users/@me/channels",
                Some(json!({ "recipient_id": user })),
            )
            .await?;
        let channel = opened.get("id").and_then(Value::as_str).ok_or_else(|| {
            AsyncError::Channel("discord /users/@me/channels: no channel id in response".into())
        })?;
        self.call(
            Method::POST,
            &format!("/channels/{channel}/messages"),
            Some(payload),
        )
        .await?;
        Ok(())
    }

    /// Translate one [`ChannelAction`] into Discord API calls.
    pub(crate) async fn perform(&self, action: &ChannelAction) -> Result<()> {
        match action {
            // Both ephemeral shapes land in a DM — see the module docs.
            ChannelAction::Ephemeral { user, text, .. } => {
                self.direct_message(user, private_message(text, &[]))
                    .await?;
            }
            ChannelAction::EphemeralWithButtons {
                user,
                text,
                buttons,
                ..
            } => {
                self.direct_message(user, private_message(text, buttons))
                    .await?;
            }
            ChannelAction::ThreadReply {
                conversation,
                thread_root,
                text,
            } => {
                // Discord threads a reply by referencing the message it
                // answers. `fail_if_not_exists: false` degrades a reply to a
                // plain message when the original is gone, rather than losing
                // the context card entirely.
                self.call(
                    Method::POST,
                    &format!("/channels/{conversation}/messages"),
                    Some(json!({
                        "content": content(text),
                        "message_reference": {
                            "message_id": thread_root,
                            "fail_if_not_exists": false
                        }
                    })),
                )
                .await?;
            }
            ChannelAction::Post { conversation, text } => {
                self.call(
                    Method::POST,
                    &format!("/channels/{conversation}/messages"),
                    Some(json!({ "content": content(text) })),
                )
                .await?;
            }
            ChannelAction::DirectMessage { user, text } => {
                self.direct_message(user, json!({ "content": content(text) }))
                    .await?;
            }
            ChannelAction::Replace { response_url, text } => {
                self.edit_original(
                    response_url,
                    json!({ "content": content(text), "components": [] }),
                )
                .await?;
            }
        }
        Ok(())
    }
}

/// Pull the human-readable reason out of a Discord error body.
///
/// Falls back to the raw text, because a gateway or proxy in front of Discord
/// answers with HTML, and "the first 120 characters of whatever came back" is
/// more diagnostic than "unknown error".
fn failure_reason(body: &str) -> String {
    let message = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| body.trim().to_string());
    message.chars().take(MAX_REASON_CHARS).collect()
}

/// Fit text into Discord's 2000-character `content` limit.
///
/// A long suggested rewrite would otherwise turn a nudge into a 400 and lose
/// the message entirely. Truncation lands on a character boundary and is
/// marked, so the reader can tell something was cut.
fn content(text: &str) -> String {
    if text.chars().count() <= MAX_CONTENT {
        return text.to_string();
    }
    let mut out: String = text.chars().take(MAX_CONTENT - 1).collect();
    out.push('…');
    out
}

/// The `data` object of an ephemeral interaction response: the nudge text, the
/// EPHEMERAL flag, and at most one action row of buttons.
///
/// This is what [`ChannelAction::EphemeralWithButtons`] maps to on Discord.
/// See the module docs for why today's delivery is a DM.
pub(crate) fn ephemeral_data(text: &str, buttons: &[MessageButton]) -> Value {
    let mut data = Map::new();
    data.insert("content".to_string(), json!(content(text)));
    data.insert("flags".to_string(), json!(FLAG_EPHEMERAL));
    if let Some(row) = action_row(buttons) {
        data.insert("components".to_string(), json!([row]));
    }
    Value::Object(data)
}

/// The same private nudge as a plain message create, for the DM delivery.
///
/// Identical to [`ephemeral_data`] except that `flags` is dropped: EPHEMERAL
/// is only meaningful on an interaction response, and Discord does not
/// document what a message create does with a flag it does not let you set —
/// so it is removed rather than sent on a bet. A DM does not need the bit
/// anyway; it is already visible to one person.
fn private_message(text: &str, buttons: &[MessageButton]) -> Value {
    let mut data = ephemeral_data(text, buttons);
    if let Some(object) = data.as_object_mut() {
        object.remove("flags");
    }
    data
}

/// One action row of buttons, or `None` when the nudge must go out without
/// them.
///
/// Discord gives a button a single opaque `custom_id` capped at **100
/// characters**, where Slack has a separate 2000-character `value`. Ours has
/// to carry the `action_id` AND its payload, so a long suggested rewrite does
/// not fit. When it does not, the whole row is dropped and the nudge is sent
/// as text: Discord would reject the message outright otherwise, and losing
/// the buttons is much better than losing the suggestion they act on.
///
/// A short rewrite fits and keeps its buttons — this is a cap, not a ban.
fn action_row(buttons: &[MessageButton]) -> Option<Value> {
    if buttons.is_empty() {
        return None;
    }
    if buttons.len() > MAX_ROW_BUTTONS {
        tracing::warn!(
            count = buttons.len(),
            max = MAX_ROW_BUTTONS,
            "discord: too many buttons for one action row — extras dropped"
        );
    }
    let mut elements = Vec::new();
    for button in buttons.iter().take(MAX_ROW_BUTTONS) {
        let custom_id = join_custom_id(&button.action_id, &button.value);
        let length = custom_id.chars().count();
        if length > MAX_CUSTOM_ID {
            // The payload itself is NEVER logged — it is the user's message.
            tracing::warn!(
                action_id = %button.action_id,
                length,
                max = MAX_CUSTOM_ID,
                "discord: custom_id over the cap — sending this nudge without buttons"
            );
            return None;
        }
        elements.push(json!({
            "type": COMPONENT_BUTTON,
            "style": button_style(button.style),
            "label": label(button),
            "custom_id": custom_id,
        }));
    }
    Some(json!({
        "type": COMPONENT_ACTION_ROW,
        "components": elements,
    }))
}

/// Discord button styles are integers, not names.
fn button_style(style: ButtonStyle) -> u64 {
    match style {
        ButtonStyle::Primary => 1, // blurple
        ButtonStyle::Default => 2, // grey — Discord calls it Secondary
        ButtonStyle::Danger => 4,  // red
    }
}

/// A button label Discord will accept: never empty (it falls back to the
/// `action_id`, as on Slack) and never over 80 characters.
fn label(button: &MessageButton) -> String {
    let source = if button.label.is_empty() {
        &button.action_id
    } else {
        &button.label
    };
    source.chars().take(MAX_LABEL).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::{nudge_buttons, ACTION_DISMISS, ACTION_POST_REWRITE};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::mpsc::{channel, Receiver};
    use std::time::Duration;

    #[test]
    fn an_ephemeral_carries_flag_64_and_an_action_row_of_buttons() {
        // Short enough that the payload fits inside a 100-char custom_id.
        let buttons = nudge_buttons("1122", "add the link");
        let data = ephemeral_data("👋 your message may be missing context", &buttons);

        assert_eq!(data["content"], "👋 your message may be missing context");
        // 1 << 6 — the EPHEMERAL bit, and the reason nobody else sees a nudge.
        assert_eq!(data["flags"], json!(64));

        let components = data["components"].as_array().expect("components array");
        assert_eq!(components.len(), 1, "buttons live in exactly one row");
        assert_eq!(components[0]["type"], json!(1));

        let elements = components[0]["components"]
            .as_array()
            .expect("row elements");
        assert_eq!(elements.len(), 2);

        let post = &elements[0];
        assert_eq!(post["type"], json!(2));
        assert_eq!(post["style"], json!(1)); // Primary → blurple
        assert_eq!(post["label"], "Post this");
        let custom_id = post["custom_id"].as_str().expect("custom_id");
        assert!(custom_id.starts_with(ACTION_POST_REWRITE));
        assert!(custom_id.contains("add the link"));
        assert!(custom_id.chars().count() <= MAX_CUSTOM_ID);

        let dismiss = &elements[1];
        assert_eq!(dismiss["style"], json!(2)); // Default → Secondary/grey
        assert_eq!(dismiss["label"], "Dismiss");
        // No payload: the custom_id is the bare action_id, not "dismiss:".
        assert_eq!(dismiss["custom_id"], ACTION_DISMISS);
    }

    #[test]
    fn an_oversized_custom_id_degrades_to_a_button_less_nudge() {
        // A realistic long rewrite: `RewritePayload` encodes up to ~1900
        // characters, roughly 19x what a Discord custom_id allows.
        let buttons = nudge_buttons("1122", &"context ".repeat(40));
        let over = join_custom_id(&buttons[0].action_id, &buttons[0].value);
        assert!(over.chars().count() > MAX_CUSTOM_ID, "precondition");

        let data = ephemeral_data("please add context", &buttons);

        // Degraded, not errored, and not silently sending something Discord
        // would reject: the nudge text — the part that carries the value —
        // still goes out.
        assert!(data.get("components").is_none());
        assert_eq!(data["content"], "please add context");
        assert_eq!(data["flags"], json!(64));
    }

    #[test]
    fn a_button_less_nudge_emits_no_components() {
        let data = ephemeral_data("just text", &[]);
        assert!(data.get("components").is_none());
        assert_eq!(data["content"], "just text");
    }

    #[test]
    fn the_dm_delivery_drops_the_ephemeral_flag_but_keeps_the_buttons() {
        let buttons = nudge_buttons("1122", "add the link");
        let body = private_message("private nudge", &buttons);

        // A plain message create is not an interaction response; sending a
        // flag Discord does not allow there is a bet we do not take.
        assert!(body.get("flags").is_none());
        assert_eq!(body["content"], "private nudge");
        assert!(body["components"][0]["components"]
            .as_array()
            .is_some_and(|elements| elements.len() == 2));
    }

    #[test]
    fn content_is_truncated_to_discords_limit_on_a_char_boundary() {
        let short = "héllo";
        assert_eq!(content(short), short);

        // Multi-byte characters: a byte-wise cut here would panic or emit
        // invalid UTF-8.
        let long = "é".repeat(MAX_CONTENT + 50);
        let cut = content(&long);
        assert_eq!(cut.chars().count(), MAX_CONTENT);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn a_long_label_is_trimmed_and_an_empty_one_falls_back_to_the_action_id() {
        let long = MessageButton {
            action_id: "post_rewrite".to_string(),
            label: "L".repeat(200),
            value: String::new(),
            style: ButtonStyle::Primary,
        };
        assert_eq!(label(&long).chars().count(), MAX_LABEL);

        let unlabelled = MessageButton {
            action_id: "dismiss".to_string(),
            label: String::new(),
            value: String::new(),
            style: ButtonStyle::Default,
        };
        assert_eq!(label(&unlabelled), "dismiss");
    }

    #[test]
    fn a_row_never_exceeds_five_buttons() {
        let buttons: Vec<MessageButton> = (0..8)
            .map(|i| MessageButton {
                action_id: format!("a{i}"),
                label: format!("Button {i}"),
                value: String::new(),
                style: ButtonStyle::Default,
            })
            .collect();
        let row = action_row(&buttons).expect("a row");
        assert_eq!(
            row["components"].as_array().map(Vec::len),
            Some(MAX_ROW_BUTTONS)
        );
    }

    #[test]
    fn a_failure_body_yields_discords_own_message_and_nothing_more() {
        let reason = failure_reason(r#"{"message":"Missing Permissions","code":50013}"#);
        assert_eq!(reason, "Missing Permissions");

        // Non-JSON (a proxy's HTML error page) still says something useful.
        assert_eq!(failure_reason("  502 Bad Gateway  "), "502 Bad Gateway");

        let long = failure_reason(&"x".repeat(500));
        assert_eq!(long.chars().count(), MAX_REASON_CHARS);
    }

    /// One-shot HTTP server: accepts a single request, publishes it as
    /// `"<request line>\n<headers>\n\n<body>"`, and answers with `status`
    /// (a full status line) and `reply`.
    fn one_shot(status: &'static str, reply: &'static str) -> (String, Receiver<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept one request");
            let mut reader = BufReader::new(stream);
            let mut request = String::new();
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).expect("read header line") == 0 {
                    break;
                }
                let lower = line.to_ascii_lowercase();
                if let Some(value) = lower.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap_or(0);
                }
                let end_of_headers = line == "\r\n" || line == "\n";
                request.push_str(&line);
                if end_of_headers {
                    break;
                }
            }
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).expect("read body");
            request.push_str(&String::from_utf8_lossy(&body));
            tx.send(request).expect("publish captured request");
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{reply}",
                reply.len()
            );
            let mut stream = reader.into_inner();
            stream
                .write_all(response.as_bytes())
                .expect("write response");
            stream.flush().expect("flush response");
        });
        (format!("http://{addr}"), rx)
    }

    #[tokio::test]
    async fn a_thread_reply_posts_a_message_reference_with_the_bot_token() {
        let (base, requests) = one_shot("200 OK", r#"{"id":"999"}"#);
        let discord = DiscordChannel::for_test(&base);

        discord
            .perform(&ChannelAction::ThreadReply {
                conversation: "C1".to_string(),
                thread_root: "M1".to_string(),
                text: "🔎 Context: …".to_string(),
            })
            .await
            .expect("thread reply succeeds");

        let request = requests
            .recv_timeout(Duration::from_secs(5))
            .expect("captured request");
        assert!(
            request.starts_with("POST /channels/C1/messages "),
            "{request}"
        );
        assert!(request.to_ascii_lowercase().contains("authorization: bot "));

        let body = request.split_once("\r\n\r\n").expect("request body").1;
        let payload: Value = serde_json::from_str(body).expect("JSON body");
        assert_eq!(payload["content"], "🔎 Context: …");
        assert_eq!(payload["message_reference"]["message_id"], "M1");
        assert_eq!(
            payload["message_reference"]["fail_if_not_exists"],
            json!(false)
        );
    }

    #[tokio::test]
    async fn replace_patches_the_original_interaction_response_without_a_bot_token() {
        let (base, requests) = one_shot("200 OK", r#"{"id":"1"}"#);
        let discord = DiscordChannel::for_test(&base);
        let response_url = format!("{base}/webhooks/290926444748734465/interaction-token");

        discord
            .perform(&ChannelAction::Replace {
                response_url,
                text: "posted ✅".to_string(),
            })
            .await
            .expect("replace succeeds");

        let request = requests
            .recv_timeout(Duration::from_secs(5))
            .expect("captured request");
        assert!(
            request.starts_with(
                "PATCH /webhooks/290926444748734465/interaction-token/messages/@original "
            ),
            "{request}"
        );
        // The interaction token in the URL is the whole authorization; sending
        // the bot token here would leak it to a webhook path.
        assert!(!request.to_ascii_lowercase().contains("authorization:"));

        let body = request.split_once("\r\n\r\n").expect("request body").1;
        let payload: Value = serde_json::from_str(body).expect("JSON body");
        assert_eq!(payload["content"], "posted ✅");
    }

    #[tokio::test]
    async fn a_failed_interaction_edit_never_echoes_the_token() {
        let (base, _requests) = one_shot("404 Not Found", r#"{"message":"Unknown Webhook"}"#);
        let discord = DiscordChannel::for_test(&base);

        let err = discord
            .perform(&ChannelAction::Replace {
                response_url: format!("{base}/webhooks/1/super-secret-token"),
                text: "nope".to_string(),
            })
            .await
            .expect_err("a 404 is an error");

        match err {
            AsyncError::Channel(message) => {
                assert!(message.contains("Unknown Webhook"), "{message}");
                assert!(!message.contains("super-secret-token"), "{message}");
            }
            other => panic!("expected Channel error, got {other:?}"),
        }
    }
}
