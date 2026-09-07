//! Ordinary guild messages enter through the Discord Gateway, independently of
//! signed interaction webhooks. The runtime owns the renewable receiver lease.

use crate::DiscordChannel;
use ever_async_core::{
    chrono::Utc, AsyncError, InboundEvent, Result, Storage, UserRef, DEFAULT_TENANT,
};
use futures::StreamExt;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};
use twilight_gateway::{
    queue::{InMemoryQueue, Queue},
    ConfigBuilder, Intents, Message, Shard, ShardId,
};

const CONTENT_FLAGS: u64 = (1 << 18) | (1 << 19);

pub fn message_content_enabled(application: &Value) -> bool {
    application
        .get("flags")
        .and_then(Value::as_u64)
        .is_some_and(|flags| flags & CONTENT_FLAGS != 0)
}

// One in-process queue per application; the storage permit extends pacing to
// other replicas. Keys contain public application IDs, never bot tokens.
static QUEUES: OnceLock<Mutex<HashMap<String, InMemoryQueue>>> = OnceLock::new();

#[derive(Clone)]
struct IdentifyQueue {
    local: InMemoryQueue,
    application: String,
    channel: DiscordChannel,
    storage: Arc<dyn Storage>,
    failure: mpsc::UnboundedSender<&'static str>,
}
impl Queue for IdentifyQueue {
    fn enqueue(&self, shard: u32) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        let local = self.local.enqueue(shard);
        let this = self.clone();
        tokio::spawn(async move {
            if local.await.is_err() || tx.is_closed() {
                return;
            }
            for _ in 0..10 {
                if tx.is_closed() {
                    return;
                }
                // Check Discord's current daily budget on every permit attempt.
                // Leave five starts in reserve, including for external recovery.
                let budget = this.channel.gateway_info().await;
                if let Ok(info) = budget {
                    if info
                        .pointer("/session_start_limit/remaining")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        <= 5
                    {
                        let _ = this.failure.send("Discord Gateway session-start budget is exhausted; retry after Discord resets it");
                        return;
                    }
                    if tx.is_closed() {
                        return;
                    }
                    let attempt_second = Utc::now().timestamp();
                    if matches!(
                        tokio::time::timeout(
                            Duration::from_secs(3),
                            this.storage
                                .claim_discord_identify(&this.application, attempt_second)
                        )
                        .await,
                        Ok(Ok(true))
                    ) && Utc::now().timestamp() == attempt_second
                    {
                        let _ = tx.send(());
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_secs(6)).await;
            }
            let _ = this
                .failure
                .send("Discord Gateway identify authorization is unavailable");
        });
        rx
    }
}

impl DiscordChannel {
    async fn gateway_info(&self) -> Result<Value> {
        self.call(reqwest::Method::GET, "/gateway/bot", None).await
    }

    /// Run one guild receiver. Dropping this future closes its WebSocket; the
    /// core does so immediately on lease loss, disable, rotation or shutdown.
    pub async fn run_gateway(
        &self,
        guild: &str,
        application: &str,
        storage: Arc<dyn Storage>,
        events: mpsc::Sender<InboundEvent>,
    ) -> Result<()> {
        let identity = self.connection_identity(guild).await?;
        if identity.get("id").and_then(Value::as_str) != Some(application)
            || !message_content_enabled(&identity)
        {
            return Err(AsyncError::Verification("Discord Gateway requires the verified application and enabled Message Content Intent".into()));
        }
        let info = self.gateway_info().await?;
        let url = info
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| gateway_error("Discord did not return a Gateway URL"))?;
        validate_gateway_url(url, false)?;
        let shards = info
            .get("shards")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or_else(|| gateway_error("Discord did not return a valid shard count"))?;
        let guild_id = guild
            .parse::<u64>()
            .map_err(|_| gateway_error("invalid guild ID"))?;
        let local = QUEUES
            .get_or_init(Default::default)
            .lock()
            .map_err(|_| gateway_error("identify queue unavailable"))?
            .entry(application.to_owned())
            .or_default()
            .clone();
        let (failure_tx, failure_rx) = mpsc::unbounded_channel();
        let queue = IdentifyQueue {
            local,
            application: application.to_owned(),
            channel: self.clone(),
            storage,
            failure: failure_tx,
        };
        let config = ConfigBuilder::new(
            self.bot_token.clone(),
            Intents::GUILDS | Intents::GUILD_MESSAGES | Intents::MESSAGE_CONTENT,
        )
        .proxy_url(url.trim_end_matches('/').to_owned())
        .queue(queue)
        .build();
        let shard = Shard::with_config(
            ShardId::new(((guild_id >> 22) % u64::from(shards)) as u32, shards),
            config,
        );
        drive(shard, guild, application, events, failure_rx, false).await
    }
}

async fn drive<Q: Queue + Unpin>(
    mut shard: Shard<Q>,
    guild: &str,
    application: &str,
    events: mpsc::Sender<InboundEvent>,
    mut failure: mpsc::UnboundedReceiver<&'static str>,
    local_test: bool,
) -> Result<()> {
    let mut ready = false;
    let mut errors = 0;
    loop {
        tokio::select! {
            biased;
            Some(reason) = failure.recv() => return Err(gateway_error(reason)),
            item = shard.next() => {
                match item {
                    Some(Ok(Message::Text(raw))) => {
                        let frame: Value = serde_json::from_str(&raw).map_err(|_| gateway_error("invalid Discord Gateway frame"))?;
                        if frame.get("t").and_then(Value::as_str) == Some("READY") {
                            if frame.pointer("/d/application/id").and_then(Value::as_str) != Some(application) {
                                return Err(gateway_error("Discord Gateway application mismatch"));
                            }
                            validate_gateway_url(frame.pointer("/d/resume_gateway_url").and_then(Value::as_str).unwrap_or_default(), local_test)?;
                            ready = true;
                            errors = 0;
                        }
                        if frame.get("t").and_then(Value::as_str) == Some("GUILD_DELETE")
                            && frame.pointer("/d/id").and_then(Value::as_str) == Some(guild)
                            && frame.pointer("/d/unavailable").and_then(Value::as_bool) != Some(true) {
                            return Err(gateway_error("Discord bot no longer belongs to the configured server"));
                        }
                        if ready {
                            if let Some(event) = normalize_message(&frame, guild) {
                                events.send(event).await.map_err(|_| gateway_error("Gateway receiver stopped"))?;
                            }
                        }
                    }
                    Some(Ok(Message::Close(Some(frame)))) if matches!(frame.code, 4004 | 4010 | 4011 | 4012 | 4013 | 4014) => {
                        return Err(gateway_error("Discord rejected Gateway credentials, sharding or intents; verify the connection setup"));
                    }
                    Some(Ok(Message::Close(_))) => {},
                    Some(Err(_)) => {
                        // Library errors may contain a frame, so never format them.
                        errors += 1;
                        if errors >= 8 { return Err(gateway_error("Discord Gateway retry limit reached")); }
                    }
                    None => return Err(gateway_error("Discord Gateway stopped")),
                }
            }
        }
    }
}

fn gateway_error(message: &str) -> AsyncError {
    AsyncError::Channel(message.into())
}
fn validate_gateway_url(value: &str, local_test: bool) -> Result<()> {
    let url = url::Url::parse(value).map_err(|_| gateway_error("invalid Gateway URL"))?;
    let host = url.host_str().unwrap_or_default();
    let trusted = url.scheme() == "wss"
        && host.starts_with("gateway")
        && host.ends_with(".discord.gg")
        && url.port_or_known_default() == Some(443);
    let fixture = cfg!(test) && local_test && url.scheme() == "ws" && host == "127.0.0.1";
    if !(trusted || fixture)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(gateway_error("Gateway URL is outside Discord's origin"));
    }
    Ok(())
}

fn normalize_message(frame: &Value, guild: &str) -> Option<InboundEvent> {
    if frame.get("op")?.as_u64()? != 0 {
        return None;
    }
    let is_edit = match frame.get("t")?.as_str()? {
        "MESSAGE_CREATE" => false,
        "MESSAGE_UPDATE" => true,
        _ => return None,
    };
    let data = frame.get("d")?;
    if data.get("guild_id")?.as_str()? != guild
        || data.pointer("/author/bot").and_then(Value::as_bool) == Some(true)
        || data.get("webhook_id").is_some_and(|v| !v.is_null())
        || data
            .get("type")
            .and_then(Value::as_u64)
            .is_some_and(|t| !matches!(t, 0 | 19))
    {
        return None;
    }
    let conversation = data.get("channel_id")?.as_str()?;
    let id = data.get("id")?.as_str()?;
    let content = data.get("content")?.as_str()?;
    if content.trim().is_empty() && !is_edit {
        return None;
    }
    let author = data.get("author").map(user_ref).unwrap_or(UserRef {
        id: String::new(),
        display_name: String::new(),
        is_bot: false,
    });
    if !is_edit && author.id.is_empty() {
        return None;
    }
    let mut links: Vec<String> = content
        .split_whitespace()
        .filter_map(|part| {
            let part = part.trim_matches(|c: char| matches!(c, '<' | '>' | '(' | ')' | ',' | '.'));
            let url = url::Url::parse(part).ok()?;
            matches!(url.scheme(), "http" | "https").then(|| part.to_owned())
        })
        .collect();
    if let Some(attachments) = data.get("attachments").and_then(Value::as_array) {
        links.extend(
            attachments
                .iter()
                .filter_map(|a| a.get("url").and_then(Value::as_str).map(str::to_owned)),
        );
    }
    let reference = data.get("message_reference");
    let thread_root = reference
        .filter(|r| {
            r.get("channel_id")
                .and_then(Value::as_str)
                .is_none_or(|c| c == conversation)
                && r.get("guild_id")
                    .and_then(Value::as_str)
                    .is_none_or(|g| g == guild)
        })
        .and_then(|r| r.get("message_id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some(InboundEvent {
        connection_id: None,
        tenant: DEFAULT_TENANT.into(),
        channel: "discord".into(),
        workspace: guild.into(),
        conversation: conversation.into(),
        message_id: id.into(),
        thread_root,
        author,
        text: content.into(),
        links,
        mentions: data
            .get("mentions")
            .and_then(Value::as_array)
            .map(|users| users.iter().map(user_ref).collect())
            .unwrap_or_default(),
        is_edit,
        received_at: Utc::now(),
    })
}
fn user_ref(value: &Value) -> UserRef {
    UserRef {
        id: value
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        display_name: value
            .get("global_name")
            .and_then(Value::as_str)
            .or_else(|| value.get("username").and_then(Value::as_str))
            .unwrap_or_default()
            .into(),
        is_bot: value.get("bot").and_then(Value::as_bool).unwrap_or(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::SinkExt;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio_websockets::{Message as WsMessage, ServerBuilder, WebSocketStream};

    async fn budget_api(remaining: u64) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut chunk = [0; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let count = stream.read(&mut chunk).await.unwrap();
                    if count == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..count]);
                }
                let request = String::from_utf8(request).unwrap();
                assert!(request.starts_with("GET /gateway/bot "));
                assert!(request
                    .to_ascii_lowercase()
                    .contains("authorization: bot not-a-real-token"));
                let body = json!({"session_start_limit":{"remaining":remaining}}).to_string();
                let response=format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",body.len());
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (base, task)
    }
    #[tokio::test]
    async fn identify_requires_live_budget_and_consumes_atomic_application_permit() {
        let storage: Arc<dyn Storage> = Arc::new(ever_async_core::MemoryStorage::new());
        let (base, server) = budget_api(100).await;
        let (failure_tx, _failure_rx) = mpsc::unbounded_channel();
        let queue = IdentifyQueue {
            local: InMemoryQueue::new(0, 100, Duration::from_secs(60), 100),
            application: "456".into(),
            channel: DiscordChannel::for_test(&base),
            storage: storage.clone(),
            failure: failure_tx,
        };
        tokio::time::timeout(Duration::from_secs(8), queue.enqueue(0))
            .await
            .unwrap()
            .unwrap();
        assert!(!storage
            .claim_discord_identify("456", Utc::now().timestamp())
            .await
            .unwrap());
        let mut second = queue.enqueue(0);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut second)
                .await
                .is_err()
        );
        drop(second);
        server.abort();

        let (base, server) = budget_api(5).await;
        let (failure_tx, mut failure_rx) = mpsc::unbounded_channel();
        let queue = IdentifyQueue {
            local: InMemoryQueue::new(0, 100, Duration::from_secs(60), 100),
            application: "789".into(),
            channel: DiscordChannel::for_test(&base),
            storage: storage.clone(),
            failure: failure_tx,
        };
        assert!(
            tokio::time::timeout(Duration::from_secs(5), queue.enqueue(0))
                .await
                .unwrap()
                .is_err()
        );
        assert!(failure_rx.recv().await.unwrap().contains("budget"));
        assert!(storage
            .claim_discord_identify("789", Utc::now().timestamp())
            .await
            .unwrap());
        server.abort();
    }

    async fn send(ws: &mut WebSocketStream<TcpStream>, value: Value) {
        ws.send(WsMessage::text(value.to_string())).await.unwrap();
    }
    async fn until_op(ws: &mut WebSocketStream<TcpStream>, op: u64) -> Value {
        loop {
            let message = ws.next().await.unwrap().unwrap();
            let Some(raw) = message.as_text() else {
                continue;
            };
            let value: Value = serde_json::from_str(raw).unwrap();
            if value["op"] == op {
                return value;
            }
            assert_eq!(value["op"], 1, "unexpected opcode while awaiting {op}");
            send(ws, json!({"op":11})).await;
        }
    }
    async fn until_heartbeat_sequence(
        ws: &mut WebSocketStream<TcpStream>,
        sequence: u64,
    ) -> Vec<Option<u64>> {
        let mut observed = Vec::new();
        loop {
            let heartbeat = until_op(ws, 1).await;
            let received = heartbeat["d"].as_u64();
            assert!(
                heartbeat["d"].is_null() || received.is_some_and(|s| s <= sequence),
                "heartbeat cannot acknowledge an unsent dispatch"
            );
            observed.push(received);
            if received == Some(sequence) {
                // The caller decides whether to ACK this heartbeat or exercise
                // the timeout. Earlier heartbeats must always be acknowledged.
                return observed;
            }
            send(ws, json!({"op":11})).await;
        }
    }
    fn message(sequence: u64, id: &str, guild: &str) -> Value {
        json!({"op":0,"s":sequence,"t":"MESSAGE_CREATE","d":{"guild_id":guild,"channel_id":"456","id":id,"author":{"id":"101","username":"Ada"},"content":"Please review my task"}})
    }
    fn ready(url: &str) -> Value {
        json!({"op":0,"s":1,"t":"READY","d":{"application":{"id":"456"},"session_id":"fixture-session","resume_gateway_url":url}})
    }

    #[tokio::test]
    async fn real_gateway_heartbeats_and_resumes_without_reidentifying_and_filters_other_guilds() {
        exercise_resume(false, 3).await;
    }
    #[tokio::test]
    async fn missing_heartbeat_ack_reconnects_and_resumes() {
        exercise_resume(true, 3).await;
    }
    #[tokio::test]
    async fn reconnect_after_ready_replays_dispatches_from_the_received_sequence() {
        exercise_resume(false, 1).await;
    }
    #[tokio::test]
    async fn reconnect_after_foreign_guild_dispatch_preserves_its_sequence() {
        exercise_resume(false, 2).await;
    }

    async fn exercise_resume(miss_ack: bool, resume_sequence: u64) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server_url = url.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (_, mut ws) = ServerBuilder::new().accept(stream).await.unwrap();
            send(&mut ws, json!({"op":10,"d":{"heartbeat_interval":100}})).await;
            let identify = until_op(&mut ws, 2).await;
            assert_eq!(identify["d"]["intents"], json!(1 | 512 | 32768));
            send(&mut ws, ready(&server_url)).await;
            // Force the legal ordering that CI exposed: a heartbeat between
            // READY and the next dispatch, even if the timer has not fired.
            send(&mut ws, json!({"op":1,"d":null})).await;
            let dispatches = [message(2, "wrong", "999"), message(3, "first", "123")];
            for dispatch in &dispatches {
                if dispatch["s"].as_u64().unwrap() <= resume_sequence {
                    send(&mut ws, dispatch.clone()).await;
                }
            }
            // Queuing a WebSocket write does not prove the client received it.
            // ACK intervening heartbeats, then require proof of this sequence.
            let heartbeats = until_heartbeat_sequence(&mut ws, resume_sequence).await;
            assert!(
                heartbeats.contains(&Some(1)),
                "READY heartbeat must be exercised"
            );
            if !miss_ack {
                send(&mut ws, json!({"op":11})).await;
                send(&mut ws, json!({"op":7,"d":null})).await;
            }
            // Drive the close handshake after the reconnect opcode or ACK timeout.
            while let Some(Ok(frame)) = ws.next().await {
                if frame.is_close() {
                    break;
                }
            }
            drop(ws);
            let (stream, _) = listener.accept().await.unwrap();
            let (_, mut ws) = ServerBuilder::new().accept(stream).await.unwrap();
            send(&mut ws, json!({"op":10,"d":{"heartbeat_interval":100}})).await;
            let resume = until_op(&mut ws, 6).await;
            assert_eq!(resume["d"]["session_id"], "fixture-session");
            assert_eq!(resume["d"]["seq"], resume_sequence);
            // Discord replays dispatches after the client's last received
            // sequence before RESUMED. An early reconnect must lose no messages.
            for dispatch in dispatches {
                if dispatch["s"].as_u64().unwrap() > resume_sequence {
                    send(&mut ws, dispatch).await;
                }
            }
            send(&mut ws, json!({"op":0,"s":4,"t":"RESUMED","d":{}})).await;
            send(&mut ws, message(5, "second", "123")).await;
        });
        let (tx, mut rx) = mpsc::channel(8);
        let (_failure_tx, failure_rx) = mpsc::unbounded_channel();
        let config = ConfigBuilder::new(
            "test-bot-token".into(),
            Intents::GUILDS | Intents::GUILD_MESSAGES | Intents::MESSAGE_CONTENT,
        )
        .proxy_url(url)
        .queue(InMemoryQueue::new(0, 100, Duration::from_secs(60), 100))
        .build();
        let receiver = tokio::spawn(async move {
            drive(
                Shard::with_config(ShardId::ONE, config),
                "123",
                "456",
                tx,
                failure_rx,
                true,
            )
            .await
        });
        let server_abort = server.abort_handle();
        let received = tokio::time::timeout(Duration::from_secs(12), async {
            tokio::try_join!(
                async { server.await.map_err(|error| error.to_string()) },
                async {
                    let first = rx
                        .recv()
                        .await
                        .ok_or("receiver stopped before first message")?;
                    let second = rx
                        .recv()
                        .await
                        .ok_or("receiver stopped before second message")?;
                    Ok::<_, String>([first, second])
                }
            )
        })
        .await;
        receiver.abort();
        server_abort.abort();
        let (_, [first, second]) = received.unwrap().expect("Gateway fixture failed");
        assert_eq!(first.message_id, "first");
        assert_eq!(second.message_id, "second");
    }

    #[test]
    fn intent_and_gateway_origins_are_checked_without_exposing_credentials() {
        assert!(!message_content_enabled(&json!({"flags":0})));
        assert!(message_content_enabled(&json!({"flags":1<<18})));
        assert!(message_content_enabled(&json!({"flags":1<<19})));
        assert!(validate_gateway_url("wss://gateway.discord.gg", false).is_ok());
        assert!(validate_gateway_url("wss://gateway-us-east1-b.discord.gg", false).is_ok());
        for url in [
            "wss://gateway.discord.gg.evil.example",
            "ws://gateway.discord.gg",
            "wss://user:secret@gateway.discord.gg",
            "ws://127.0.0.1:123",
        ] {
            let error = validate_gateway_url(url, false).unwrap_err();
            assert!(!format!("{error:?}").contains("secret"));
        }
    }
    #[test]
    fn messages_are_guild_scoped_and_keep_links_replies_and_partial_edits() {
        let frame = json!({"op":0,"t":"MESSAGE_CREATE","d":{"guild_id":"123","channel_id":"456","id":"789","author":{"id":"101","username":"Ada"},"content":"Please review https://example.com/task","mentions":[{"id":"202","username":"Bea"}]}});
        let event = normalize_message(&frame, "123").expect("ordinary message");
        assert_eq!(event.workspace, "123");
        assert_eq!(event.author.id, "101");
        assert_eq!(event.links, vec!["https://example.com/task"]);
        assert_eq!(event.mentions[0].id, "202");
        assert!(normalize_message(&frame, "other").is_none());
        let mut bot = frame.clone();
        bot["d"]["author"]["bot"] = json!(true);
        assert!(normalize_message(&bot, "123").is_none());
        let edit = json!({"op":0,"t":"MESSAGE_UPDATE","d":{"guild_id":"123","channel_id":"456","id":"789","content":"corrected"}});
        assert!(normalize_message(&edit, "123").unwrap().is_edit);
        let mut reply = frame.clone();
        reply["d"]["type"] = json!(19);
        reply["d"]["message_reference"] =
            json!({"message_id":"777","channel_id":"456","guild_id":"123"});
        assert_eq!(
            normalize_message(&reply, "123")
                .unwrap()
                .thread_root
                .as_deref(),
            Some("777")
        );
    }
}
