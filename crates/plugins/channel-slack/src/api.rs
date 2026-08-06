//! Slack Web API egress: JSON POSTs with bearer auth.
//!
//! Slack signals most failures as HTTP 200 + `{"ok": false, "error": "..."}`
//! — the `ok` field is the real status and is checked on every call.

use ever_async_core::{AsyncError, ChannelAction, Result};
use serde_json::{json, Value};

use crate::SlackChannel;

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

    /// Translate one [`ChannelAction`] into Slack Web API calls.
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
        }
        Ok(())
    }
}
