//! Slack egress: Web API calls with bearer auth, plus the one endpoint that
//! is not a Web API call — an interactivity `response_url` webhook.
//!
//! Slack signals most Web API failures as HTTP 200 + `{"ok": false, "error":
//! "..."}` — the `ok` field is the real status and is checked on every call.
//! A `response_url` answers differently (see [`SlackChannel::respond`]).

use ever_async_core::{AsyncError, ButtonStyle, ChannelAction, MessageButton, Result};
use serde_json::{json, Map, Value};

use crate::SlackChannel;

/// Failure text kept out of an error message beyond this length.
const MAX_REASON_CHARS: usize = 120;

impl SlackChannel {
    /// POST one Web API method; returns the decoded body once `ok == true`.
    pub(crate) async fn call(&self, method: &str, payload: Value) -> Result<Value> {
        let url = format!("{}/{}", self.api_base, method);
        let response = self
            .http
            .post(&url)
            .bearer_auth(&self.bot_token)
            .json(&payload)
            .send()
            .await
            .map_err(|e| AsyncError::Http(format!("slack {method}: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            return Err(AsyncError::Http(format!("slack {method}: HTTP {status}")));
        }
        let body: Value = response
            .json()
            .await
            .map_err(|e| AsyncError::Http(format!("slack {method}: decode body: {e}")))?;
        if body.get("ok").and_then(Value::as_bool) != Some(true) {
            let error = body
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown_error");
            tracing::warn!(method, error, "slack API call failed");
            return Err(AsyncError::Channel(format!("slack {method}: {error}")));
        }
        Ok(body)
    }

    /// POST to an interactivity `response_url`.
    ///
    /// This is a plain webhook, NOT a Web API call: it carries no bearer token
    /// (the URL's own one-time token is the authorization) and it answers with
    /// the bare body `ok`, not an `{"ok": true}` envelope. Because that token
    /// is a secret, the URL never reaches a log or an error message —
    /// `reqwest` errors are stripped of it with `without_url`.
    pub(crate) async fn respond(&self, response_url: &str, payload: Value) -> Result<()> {
        let response = self
            .http
            .post(response_url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| AsyncError::Http(format!("slack response_url: {}", e.without_url())))?;
        let status = response.status();
        let body = response.text().await.map_err(|e| {
            AsyncError::Http(format!(
                "slack response_url: read reply: {}",
                e.without_url()
            ))
        })?;
        if status.is_success() && body.trim() == "ok" {
            return Ok(());
        }
        // Failures come back as a short reason ("action_prohibited"), not JSON.
        let reason: String = body.trim().chars().take(MAX_REASON_CHARS).collect();
        tracing::warn!(%status, reason, "slack response_url call failed");
        Err(AsyncError::Channel(format!(
            "slack response_url: HTTP {status}: {reason}"
        )))
    }

    /// Translate one [`ChannelAction`] into Slack API calls.
    pub(crate) async fn perform(&self, action: &ChannelAction) -> Result<()> {
        match action {
            ChannelAction::Ephemeral {
                conversation,
                user,
                text,
            } => {
                self.call(
                    "chat.postEphemeral",
                    json!({ "channel": conversation, "user": user, "text": text }),
                )
                .await?;
            }
            ChannelAction::EphemeralWithButtons {
                conversation,
                user,
                text,
                buttons,
            } => {
                self.call(
                    "chat.postEphemeral",
                    ephemeral_with_buttons(conversation, user, text, buttons),
                )
                .await?;
            }
            ChannelAction::ThreadReply {
                conversation,
                thread_root,
                text,
            } => {
                self.call(
                    "chat.postMessage",
                    json!({ "channel": conversation, "thread_ts": thread_root, "text": text }),
                )
                .await?;
            }
            ChannelAction::Post { conversation, text } => {
                self.call(
                    "chat.postMessage",
                    json!({ "channel": conversation, "text": text }),
                )
                .await?;
            }
            ChannelAction::DirectMessage { user, text } => {
                let opened = self
                    .call("conversations.open", json!({ "users": user }))
                    .await?;
                let dm = opened
                    .pointer("/channel/id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        AsyncError::Channel(
                            "slack conversations.open: no channel id in response".into(),
                        )
                    })?;
                self.call("chat.postMessage", json!({ "channel": dm, "text": text }))
                    .await?;
            }
            ChannelAction::Replace { response_url, text } => {
                self.respond(
                    response_url,
                    json!({ "replace_original": true, "text": text }),
                )
                .await?;
            }
        }
        Ok(())
    }
}

/// `chat.postEphemeral` body for a nudge that carries buttons.
///
/// `text` stays populated alongside `blocks`: Slack uses it as the
/// notification fallback, so a push notification still says something.
fn ephemeral_with_buttons(
    conversation: &str,
    user: &str,
    text: &str,
    buttons: &[MessageButton],
) -> Value {
    let mut blocks = vec![json!({
        "type": "section",
        "text": { "type": "mrkdwn", "text": text }
    })];
    // An `actions` block with no elements is rejected, so it is only emitted
    // when there is something to click.
    if !buttons.is_empty() {
        let elements: Vec<Value> = buttons.iter().map(button_element).collect();
        blocks.push(json!({ "type": "actions", "elements": elements }));
    }
    json!({
        "channel": conversation,
        "user": user,
        "text": text,
        "blocks": blocks
    })
}

/// One Block Kit button. Slack accepts only `primary`/`danger` as `style` —
/// the literal "default" is rejected, so it is left out — and likewise
/// rejects an empty `value` or an empty label.
fn button_element(button: &MessageButton) -> Value {
    let label = if button.label.is_empty() {
        &button.action_id
    } else {
        &button.label
    };
    let mut element = Map::new();
    element.insert("type".to_string(), json!("button"));
    element.insert("action_id".to_string(), json!(button.action_id));
    element.insert(
        "text".to_string(),
        json!({ "type": "plain_text", "text": label }),
    );
    if !button.value.is_empty() {
        element.insert("value".to_string(), json!(button.value));
    }
    match button.style {
        ButtonStyle::Primary => {
            element.insert("style".to_string(), json!("primary"));
        }
        ButtonStyle::Danger => {
            element.insert("style".to_string(), json!("danger"));
        }
        ButtonStyle::Default => {}
    }
    Value::Object(element)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::{nudge_buttons, ACTION_DISMISS, ACTION_POST_REWRITE};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::mpsc::{channel, Receiver};
    use std::time::Duration;

    #[test]
    fn ephemeral_with_buttons_renders_block_kit_with_a_text_fallback() {
        let buttons = nudge_buttons("1355517523.000005", "here is the missing context");
        let body = ephemeral_with_buttons("C1", "U1", "*please* add context", &buttons);

        assert_eq!(body["channel"], "C1");
        assert_eq!(body["user"], "U1");
        // Notification fallback: clients that cannot render blocks show this.
        assert_eq!(body["text"], "*please* add context");
        assert_eq!(body["blocks"][0]["type"], "section");
        assert_eq!(body["blocks"][0]["text"]["type"], "mrkdwn");
        assert_eq!(body["blocks"][0]["text"]["text"], "*please* add context");

        let actions = &body["blocks"][1];
        assert_eq!(actions["type"], "actions");
        let elements = actions["elements"].as_array().expect("elements array");
        assert_eq!(elements.len(), 2);

        let post = &elements[0];
        assert_eq!(post["type"], "button");
        assert_eq!(post["action_id"], ACTION_POST_REWRITE);
        assert_eq!(post["text"]["type"], "plain_text");
        assert_eq!(post["text"]["text"], "Post this");
        assert_eq!(post["style"], "primary");
        assert!(post["value"]
            .as_str()
            .expect("payload value")
            .contains("here is the missing context"));

        let dismiss = &elements[1];
        assert_eq!(dismiss["action_id"], ACTION_DISMISS);
        // ButtonStyle::Default must NOT be sent — Slack rejects "default".
        assert!(dismiss.get("style").is_none());
        // An empty payload is omitted rather than sent as "".
        assert!(dismiss.get("value").is_none());
    }

    #[test]
    fn a_button_less_nudge_emits_no_actions_block() {
        let body = ephemeral_with_buttons("C1", "U1", "just text", &[]);
        let blocks = body["blocks"].as_array().expect("blocks array");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["type"], "section");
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
                "HTTP/1.1 {status}\r\ncontent-type: text/plain\r\ncontent-length: {}\r\n\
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
    async fn replace_posts_replace_original_to_the_response_url() {
        let (base, requests) = one_shot("200 OK", "ok");
        let slack = SlackChannel::for_test("secret", &base);
        let action = ChannelAction::Replace {
            response_url: format!("{base}/actions/T024BE7LD/1234/abcd"),
            text: "posted ✅".to_string(),
        };

        slack.perform(&action).await.expect("replace succeeds");

        let request = requests
            .recv_timeout(Duration::from_secs(5))
            .expect("captured request");
        assert!(request.starts_with("POST /actions/T024BE7LD/1234/abcd "));
        // A webhook, not a Web API call: no bearer token is attached.
        assert!(!request.to_ascii_lowercase().contains("authorization:"));
        let body = request.split_once("\r\n\r\n").expect("request body").1;
        let payload: Value = serde_json::from_str(body).expect("JSON body");
        assert_eq!(payload["replace_original"], json!(true));
        assert_eq!(payload["text"], "posted ✅");
    }

    #[tokio::test]
    async fn a_response_url_reply_other_than_ok_is_an_error() {
        let (base, _requests) = one_shot("200 OK", "action_prohibited");
        let slack = SlackChannel::for_test("secret", &base);
        let action = ChannelAction::Replace {
            response_url: format!("{base}/actions/T1/1/x"),
            text: "nope".to_string(),
        };

        let err = slack
            .perform(&action)
            .await
            .expect_err("200 + not ok fails");
        match err {
            AsyncError::Channel(message) => {
                assert!(message.contains("action_prohibited"), "{message}");
                // The URL carries a secret token and must never be echoed.
                assert!(!message.contains("/actions/"), "{message}");
            }
            other => panic!("expected Channel error, got {other:?}"),
        }
    }
}
