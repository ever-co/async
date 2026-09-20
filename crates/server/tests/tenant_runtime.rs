//! Real Slack HMAC + Discord Ed25519 ingress, persisted encrypted records,
//! immutable factories and provider HTTP egress. No environment mutation.
use axum::{
    body::{to_bytes, Body},
    extract::State,
    http::{HeaderMap, Request, StatusCode},
    routing::post,
    Json, Router,
};
use ed25519_dalek::{Signer, SigningKey};
use ever_async_core::*;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tower::ServiceExt;

type Calls = Arc<Mutex<Vec<(String, Value)>>>;
struct Factory {
    base: String,
    resolved: Arc<Mutex<Vec<(String, ResolveQuery)>>>,
}
struct Connector {
    id: String,
    resolved: Arc<Mutex<Vec<(String, ResolveQuery)>>>,
}
struct Rewriter;
#[async_trait]
impl LlmProvider for Rewriter {
    fn info(&self) -> PluginInfo {
        PluginInfo::new("rewrite", "Rewrite fixture", "test", PluginKind::Llm)
    }
    async fn classify(&self, event: &InboundEvent, _: &Charter) -> Result<Classification> {
        Ok(heuristic_classify(event).classification)
    }
    async fn suggest_rewrite(
        &self,
        _: &InboundEvent,
        _: &[ContextItem],
        _: &Charter,
    ) -> Result<String> {
        Ok("Please review https://example.com/task and leave feedback by Friday. ".repeat(8))
    }
}
#[async_trait]
impl ConnectorPlugin for Connector {
    fn info(&self) -> PluginInfo {
        PluginInfo::new("gauzy", "Gauzy fixture", "test", PluginKind::Connector)
    }
    async fn resolve(&self, query: &ResolveQuery) -> Result<Vec<ContextItem>> {
        self.resolved
            .lock()
            .unwrap()
            .push((self.id.clone(), query.clone()));
        Ok(vec![])
    }
}
#[async_trait]
impl ConnectionFactory for Factory {
    async fn verify(&self, c: &ResolvedConnection) -> Result<VerifiedConnection> {
        Ok(VerifiedConnection {
            settings: c.record.settings.clone(),
            workspace: c.record.workspace.clone(),
        })
    }
    fn channel(&self, c: &ResolvedConnection) -> Result<Arc<dyn ChannelPlugin>> {
        match c.record.provider.as_str() {
            "slack" => Ok(Arc::new(
                ever_async_channel_slack::SlackChannel::from_credentials(
                    c.secrets.get("signing_secret").unwrap(),
                    c.secrets.get("bot_token").unwrap(),
                    Some(&self.base),
                    Some("UBOT"),
                )?,
            )),
            "discord" => Ok(Arc::new(
                ever_async_channel_discord::DiscordChannel::from_credentials(
                    c.record.settings["public_key"].as_str().unwrap(),
                    c.secrets.get("bot_token").unwrap(),
                    Some(&self.base),
                )?,
            )),
            _ => Err(AsyncError::Config("fixture provider".into())),
        }
    }
    fn connector(
        &self,
        c: &ResolvedConnection,
        _: &ResolveQuery,
    ) -> Result<Arc<dyn ConnectorPlugin>> {
        Ok(Arc::new(Connector {
            id: c.record.id.clone(),
            resolved: self.resolved.clone(),
        }))
    }
}
struct Harness {
    store: Arc<dyn Storage>,
    cipher: ConnectionCipher,
    runtime: Arc<ConnectionRuntime>,
    pipeline: Arc<Pipeline>,
    router: Router,
    calls: Calls,
    resolved: Arc<Mutex<Vec<(String, ResolveQuery)>>>,
}
async fn egress(
    State(calls): State<Calls>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    calls.lock().unwrap().push((
        headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap()
            .into(),
        body,
    ));
    Json(json!({"ok":true}))
}
async fn open_dm() -> Json<Value> {
    Json(json!({"id":"DM"}))
}
impl Harness {
    async fn new() -> Self {
        let calls = Calls::default();
        let api = Router::new()
            .route("/chat.postEphemeral", post(egress))
            .route("/chat.postMessage", post(egress))
            .route("/channels/C1/messages", post(egress))
            .route("/channels/DM/messages", post(egress))
            .route("/users/@me/channels", post(open_dm))
            .with_state(calls.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
        let store: Arc<dyn Storage> = Arc::new(SqliteStorage::open(":memory:").unwrap());
        let cipher =
            ConnectionCipher::from_base64("BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=").unwrap();
        let resolved = Arc::new(Mutex::new(Vec::new()));
        let runtime = ConnectionRuntime::new(
            store.clone(),
            cipher.clone(),
            Arc::new(Factory {
                base,
                resolved: resolved.clone(),
            }),
        );
        let pipeline = Self::pipeline(store.clone(), runtime.clone());
        let router = ever_async_server::router(
            pipeline.clone(),
            DigestConfig::default(),
            AuthConfig::default(),
        );
        Self {
            store,
            cipher,
            runtime,
            pipeline,
            router,
            calls,
            resolved,
        }
    }
    fn pipeline(store: Arc<dyn Storage>, runtime: Arc<ConnectionRuntime>) -> Arc<Pipeline> {
        let registry = Arc::new(PluginRegistry::new());
        registry.set_llm(Arc::new(Rewriter));
        Pipeline::with_connections(
            registry,
            store,
            ChannelPolicy {
                nudge_delay_secs: 1,
                ..Default::default()
            },
            Charter::default(),
            Some(runtime),
        )
    }
    async fn add(
        &self,
        tenant: &str,
        provider: &str,
        workspace: Option<&str>,
        settings: Value,
        enabled: bool,
    ) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        let secrets = ConnectionSecrets::new(BTreeMap::from([
            ("signing_secret".into(), format!("sign-{id}")),
            ("bot_token".into(), format!("bot-{id}")),
        ]));
        let record = TenantConnection {
            id: id.clone(),
            tenant: tenant.into(),
            provider: provider.into(),
            label: id.clone(),
            enabled,
            settings,
            workspace: workspace.map(str::to_owned),
            revision: 1,
            encrypted_secrets: self
                .cipher
                .encrypt(tenant, &id, provider, &secrets)
                .unwrap(),
        };
        let binding = workspace.map(|w| WorkspaceBinding {
            channel: provider.into(),
            workspace: w.into(),
            tenant: tenant.into(),
            label: id.clone(),
            installed_at: chrono::Utc::now(),
        });
        assert!(self
            .store
            .save_connection(tenant, &record, None, binding.as_ref())
            .await
            .unwrap());
        id
    }
    async fn enable(&self, tenant: &str, id: &str, enabled: bool) {
        let mut record = self
            .store
            .get_connection(tenant, id)
            .await
            .unwrap()
            .unwrap();
        let old = record.revision;
        record.revision += 1;
        record.enabled = enabled;
        assert!(self
            .store
            .save_connection(tenant, &record, Some(old), None)
            .await
            .unwrap());
    }
    async fn slack(&self, id: &str, workspace: &str, ts: &str, root: Option<&str>) -> StatusCode {
        let mut event = json!({"type":"message","channel":"C1","user":"U1","text":"Hi team, can I get some help please?","ts":ts});
        if let Some(root) = root {
            event["thread_ts"] = json!(root)
        }
        let body=json!({"tenant":"attacker","connection_id":"attacker","type":"event_callback","team_id":workspace,"event":event}).to_string();
        self.router
            .clone()
            .oneshot(slack_request(id, "/events", &body, &format!("sign-{id}")))
            .await
            .unwrap()
            .status()
    }
    async fn wait_calls(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if self.calls.lock().unwrap().len() >= count {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
    }
    async fn action(&self, tenant: &str, connection_id: &str) -> StoredNudgeAction {
        let connection = self
            .store
            .get_connection(tenant, connection_id)
            .await
            .unwrap()
            .unwrap();
        let action = StoredNudgeAction {
            id: uuid::Uuid::new_v4().to_string(),
            tenant: tenant.into(),
            connection_id: connection_id.into(),
            connection_revision: connection.revision,
            application_id: connection.settings["application_id"]
                .as_str()
                .unwrap()
                .into(),
            workspace: connection.workspace.unwrap(),
            conversation: "C1".into(),
            message_id: "root".into(),
            author_id: "U1".into(),
            rewrite: "Here are the details".into(),
            expires_at: chrono::Utc::now().timestamp() + 3600,
        };
        self.store.save_nudge_action(tenant, &action).await.unwrap();
        action
    }
}
fn slack_request(id: &str, path: &str, body: &str, secret: &str) -> Request<Body> {
    let timestamp = chrono::Utc::now().timestamp().to_string();
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(format!("v0:{timestamp}:{body}").as_bytes());
    Request::post(format!("/ingress/connections/{id}{path}"))
        .header("content-type", "application/json")
        .header("x-slack-request-timestamp", timestamp)
        .header(
            "x-slack-signature",
            format!("v0={}", hex::encode(mac.finalize().into_bytes())),
        )
        .body(Body::from(body.to_string()))
        .unwrap()
}
fn discord_request(id: &str, key: &SigningKey, body: Value) -> Request<Body> {
    let timestamp = chrono::Utc::now().timestamp().to_string();
    let body = body.to_string();
    let signature = key.sign(format!("{timestamp}{body}").as_bytes());
    Request::post(format!("/ingress/connections/{id}/interactions"))
        .header("content-type", "application/json")
        .header("x-signature-timestamp", timestamp)
        .header("x-signature-ed25519", hex::encode(signature.to_bytes()))
        .body(Body::from(body))
        .unwrap()
}

#[tokio::test]
async fn signed_slack_installations_isolate_same_message_ids_and_credentials_and_followups() {
    let h = Harness::new().await;
    let one = h.add("alpha", "slack", Some("T1"), json!({}), true).await;
    let two = h.add("alpha", "slack", Some("T2"), json!({}), true).await;
    let other = h.add("beta", "slack", Some("T3"), json!({}), true).await;
    assert_eq!(
        h.slack(&one, "T2", "wrong", None).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(h.slack(&one, "T1", "1", None).await, StatusCode::OK);
    assert_eq!(h.slack(&two, "T2", "1", None).await, StatusCode::OK);
    assert_eq!(h.slack(&other, "T3", "1", None).await, StatusCode::OK);
    // A correction through connection two must not cancel connection one's same-id nudge.
    assert_eq!(h.slack(&two, "T2", "2", Some("1")).await, StatusCode::OK);
    h.wait_calls(2).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let calls = h.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert!(calls
        .iter()
        .any(|(token, _)| token == &format!("Bearer bot-{one}")));
    assert!(calls
        .iter()
        .any(|(token, _)| token == &format!("Bearer bot-{other}")));
    assert!(!calls
        .iter()
        .any(|(token, _)| token == &format!("Bearer bot-{two}")));
    assert_eq!(h.pipeline.digest("alpha", 1).await.unwrap().events_seen, 3);
    assert_eq!(h.pipeline.digest("beta", 1).await.unwrap().events_seen, 1);
    assert_eq!(
        h.pipeline.digest("attacker", 1).await.unwrap().events_seen,
        0
    );
}

#[tokio::test]
async fn disabled_slack_allows_only_signed_setup_and_restart_rechecks_enabled() {
    let h = Harness::new().await;
    let one = h.add("alpha", "slack", Some("T1"), json!({}), false).await;
    let challenge = json!({"type":"url_verification","challenge":"setup"}).to_string();
    let good = h
        .router
        .clone()
        .oneshot(slack_request(
            &one,
            "/events",
            &challenge,
            &format!("sign-{one}"),
        ))
        .await
        .unwrap();
    assert_eq!(good.status(), StatusCode::OK);
    assert_eq!(to_bytes(good.into_body(), 1024).await.unwrap(), "setup");
    assert_eq!(
        h.router
            .clone()
            .oneshot(slack_request(&one, "/events", &challenge, "wrong"))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        h.slack(&one, "T1", "disabled", None).await,
        StatusCode::UNAUTHORIZED
    );
    h.enable("alpha", &one, true).await;
    let event = InboundEvent {
        connection_id: Some(one.clone()),
        tenant: "wrong".into(),
        channel: "slack".into(),
        workspace: "T1".into(),
        conversation: "C1".into(),
        message_id: "pending".into(),
        thread_root: None,
        author: UserRef {
            id: "U1".into(),
            display_name: String::new(),
            is_bot: false,
        },
        text: "Hi team, can I get some help please?".into(),
        links: vec![],
        mentions: vec![],
        is_edit: false,
        received_at: chrono::Utc::now(),
    };
    h.pipeline.clone().process_event(event).await.unwrap();
    assert_eq!(h.store.load_pending_nudges().await.unwrap().len(), 1);
    h.enable("alpha", &one, false).await;
    let restarted = Harness::pipeline(h.store.clone(), h.runtime.clone());
    restarted
        .start_background(DigestConfig::default(), NudgeConfig::default())
        .await;
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert!(h.calls.lock().unwrap().is_empty());
    assert!(h.store.load_pending_nudges().await.unwrap().is_empty());
}

#[tokio::test]
async fn discord_signed_ping_and_commands_require_verified_application_and_guild() {
    let h = Harness::new().await;
    let key = SigningKey::from_bytes(&[7; 32]);
    let id=h.add("beta","discord",Some("123"),json!({"application_id":"456","guild_id":"123","public_key":hex::encode(key.verifying_key().to_bytes())}),false).await;
    let ping = json!({"type":1,"application_id":"456"});
    let response = h
        .router
        .clone()
        .oneshot(discord_request(&id, &key, ping.clone()))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/json");
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1024).await.unwrap()).unwrap();
    assert_eq!(body, json!({"type":1}));
    assert_eq!(
        h.router
            .clone()
            .oneshot(discord_request(
                &id,
                &SigningKey::from_bytes(&[8; 32]),
                ping
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        h.router
            .clone()
            .oneshot(discord_request(
                &id,
                &key,
                json!({"type":1,"application_id":"other"})
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let command = json!({"type":2,"application_id":"456","guild_id":"123","channel_id":"C1","token":"interaction","member":{"user":{"id":"U1"}},"data":{"name":"async","options":[{"name":"off","type":1}]}});
    assert_eq!(
        h.router
            .clone()
            .oneshot(discord_request(&id, &key, command.clone()))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    h.enable("beta", &id, true).await;
    let mut wrong = command.clone();
    wrong["guild_id"] = json!("999");
    assert_eq!(
        h.router
            .clone()
            .oneshot(discord_request(&id, &key, wrong))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let response = h
        .router
        .clone()
        .oneshot(discord_request(&id, &key, command))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(body["type"], 4);
    assert_eq!(body["data"]["flags"], 64);
    assert!(
        !h.store
            .get_policy("beta", &id, "C1")
            .await
            .unwrap()
            .unwrap()
            .enabled
    );
    assert!(h
        .store
        .get_policy("alpha", &id, "C1")
        .await
        .unwrap()
        .is_none());
    let stored = h.action("beta", &id).await;
    let payload = format!("{id}:{}", stored.id);
    let button = json!({"type":3,"application_id":"456","guild_id":"123","channel_id":"C1","member":{"user":{"id":"U1"}},"data":{"custom_id":format!("post_rewrite:{payload}")}});
    let response = h
        .router
        .clone()
        .oneshot(discord_request(&id, &key, button))
        .await
        .unwrap();
    let ack: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1024).await.unwrap()).unwrap();
    assert_eq!(ack, json!({"type":6}));
    h.wait_calls(1).await;
    let calls = h.calls.lock().unwrap().clone();
    assert_eq!(calls[0].0, format!("Bot bot-{id}"));
    assert_eq!(calls[0].1["message_reference"]["message_id"], "root");
}

#[tokio::test]
async fn connector_selection_is_current_and_scoped_to_tenant_and_source_connection() {
    let h = Harness::new().await;
    let one = h.add("alpha", "slack", Some("T1"), json!({}), true).await;
    let two = h.add("alpha", "slack", Some("T2"), json!({}), true).await;
    let selected = h
        .add(
            "alpha",
            "gauzy",
            None,
            json!({"source_connection_ids":[one]}),
            true,
        )
        .await;
    let all = h.add("alpha", "gauzy", None, json!({}), true).await;
    h.add(
        "alpha",
        "gauzy",
        None,
        json!({"source_connection_ids":[]}),
        true,
    )
    .await;
    h.add("beta", "gauzy", None, json!({}), true).await;
    let mut query = ResolveQuery {
        connection_id: Some(one.clone()),
        tenant: "alpha".into(),
        channel: "slack".into(),
        workspace: "T1".into(),
        author: UserRef {
            id: "U1".into(),
            display_name: String::new(),
            is_bot: false,
        },
        text: "my task".into(),
        refs: vec![],
        conversation: "C1".into(),
    };
    for connector in h.runtime.connectors(&query).await.unwrap() {
        connector.resolve(&query).await.unwrap();
    }
    let ids: Vec<String> = h
        .resolved
        .lock()
        .unwrap()
        .iter()
        .map(|(id, _)| id.clone())
        .collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&selected));
    assert!(ids.contains(&all));
    query.connection_id = Some(two);
    query.workspace = "T2".into();
    assert_eq!(h.runtime.connectors(&query).await.unwrap().len(), 1);
    query.tenant = "beta".into();
    assert!(h.runtime.connectors(&query).await.is_err());
    query.tenant = "alpha".into();
    h.enable("alpha", &all, false).await;
    assert_eq!(h.runtime.connectors(&query).await.unwrap().len(), 0);
}

#[tokio::test]
async fn one_discord_callback_routes_signed_guilds_with_disabled_base_and_rejects_collisions() {
    let h = Harness::new().await;
    let key = SigningKey::from_bytes(&[7; 32]);
    let settings = |guild: &str| json!({"application_id":"456","guild_id":guild,"public_key":hex::encode(key.verifying_key().to_bytes())});
    let base = h
        .add("alpha", "discord", Some("123"), settings("123"), false)
        .await;
    let target = h
        .add("beta", "discord", Some("789"), settings("789"), true)
        .await;
    let command = json!({"type":2,"application_id":"456","guild_id":"789","channel_id":"C1","member":{"user":{"id":"U1"}},"data":{"name":"async","options":[{"name":"off","type":1}]}});
    let call = |body: Value| h.router.clone().oneshot(discord_request(&base, &key, body));
    assert_eq!(
        call(command.clone()).await.unwrap().status(),
        StatusCode::OK
    );
    assert!(
        !h.store
            .get_policy("beta", &target, "C1")
            .await
            .unwrap()
            .unwrap()
            .enabled
    );
    assert!(h
        .store
        .get_policy("alpha", &base, "C1")
        .await
        .unwrap()
        .is_none());
    let mut other_app = command.clone();
    other_app["application_id"] = json!("999");
    assert_eq!(
        call(other_app).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        h.router
            .clone()
            .oneshot(discord_request(
                &base,
                &SigningKey::from_bytes(&[8; 32]),
                command.clone()
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    h.enable("beta", &target, false).await;
    assert_eq!(
        call(command.clone()).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    h.enable("beta", &target, true).await;
    h.add("beta", "discord", Some("789"), settings("789"), true)
        .await;
    assert_eq!(
        call(command).await.unwrap().status(),
        StatusCode::UNAUTHORIZED,
        "ambiguous same-app guild ownership must not choose arbitrary credentials"
    );
}

fn dm_button(action: &StoredNudgeAction, user: &str) -> Value {
    json!({"type":3,"application_id":action.application_id,"channel_id":"DM","user":{"id":user},"data":{"custom_id":format!("post_rewrite:{}:{}",action.connection_id,action.id)}})
}

#[tokio::test]
async fn shared_slack_callback_routes_only_current_signature_and_workspace_with_disabled_anchor() {
    let h = Harness::new().await;
    let base = h
        .add(
            "alpha",
            "slack",
            Some("T1"),
            json!({"application_id":"A1"}),
            false,
        )
        .await;
    let target = h
        .add(
            "beta",
            "slack",
            Some("T2"),
            json!({"application_id":"A1"}),
            true,
        )
        .await;
    async fn shared_secret(h: &Harness, id: &str, secret: &str) {
        let mut record = h.store.get_connection("beta", id).await.unwrap().unwrap();
        let old = record.revision;
        record.revision += 1;
        let secrets = ConnectionSecrets::new(BTreeMap::from([
            ("signing_secret".into(), secret.into()),
            ("bot_token".into(), format!("bot-{id}")),
        ]));
        record.encrypted_secrets = h.cipher.encrypt("beta", id, "slack", &secrets).unwrap();
        assert!(h
            .store
            .save_connection("beta", &record, Some(old), None)
            .await
            .unwrap());
    }
    let body=json!({"type":"event_callback","api_app_id":"A1","team_id":"T2","event":{"type":"message","channel":"C1","user":"U1","ts":"1","text":"Hi team, can I get some help please?"}}).to_string();
    let call = |body: &str, secret: &str| {
        h.router
            .clone()
            .oneshot(slack_request(&base, "/events", body, secret))
    };
    assert_eq!(
        call(&body, &format!("sign-{base}")).await.unwrap().status(),
        StatusCode::UNAUTHORIZED,
        "anchor signature alone cannot choose another app's workspace credentials"
    );
    shared_secret(&h, &target, &format!("sign-{base}")).await;
    assert_eq!(
        call(&body, &format!("sign-{base}")).await.unwrap().status(),
        StatusCode::OK
    );
    h.wait_calls(1).await;
    assert_eq!(h.calls.lock().unwrap()[0].0, format!("Bearer bot-{target}"));
    assert_eq!(h.pipeline.digest("alpha", 1).await.unwrap().events_seen, 0);
    assert_eq!(h.pipeline.digest("beta", 1).await.unwrap().events_seen, 1);
    let command = "team_id=T2&channel_id=C1&user_id=U1&text=off&api_app_id=A1";
    assert_eq!(
        h.router
            .clone()
            .oneshot(slack_request(
                &base,
                "/commands",
                command,
                &format!("sign-{base}")
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert!(
        !h.store
            .get_policy("beta", &target, "C1")
            .await
            .unwrap()
            .unwrap()
            .enabled
    );
    let payload = RewritePayload {
        thread_root: "1".into(),
        rewrite: "Here are the required details".into(),
    }
    .encode();
    let block=json!({"type":"block_actions","api_app_id":"A1","team":{"id":"T2"},"channel":{"id":"C1"},"user":{"id":"U1"},"actions":[{"action_id":"post_rewrite","value":payload}]}).to_string();
    let form = format!("payload={}", urlencoding::encode(&block));
    assert_eq!(
        h.router
            .clone()
            .oneshot(slack_request(
                &base,
                "/interactions",
                &form,
                &format!("sign-{base}")
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    h.wait_calls(2).await;
    assert_eq!(h.calls.lock().unwrap()[1].0, format!("Bearer bot-{target}"));
    let wrong_app = body.replace("A1", "OTHER");
    assert_eq!(
        call(&wrong_app, &format!("sign-{base}"))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&body, "wrong").await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    h.enable("beta", &target, false).await;
    assert_eq!(
        call(&body, &format!("sign-{base}")).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    h.enable("beta", &target, true).await;
    let duplicate = h
        .add(
            "beta",
            "slack",
            Some("T2"),
            json!({"application_id":"A1"}),
            true,
        )
        .await;
    shared_secret(&h, &duplicate, &format!("sign-{base}")).await;
    assert_eq!(
        call(&body, &format!("sign-{base}")).await.unwrap().status(),
        StatusCode::UNAUTHORIZED,
        "ambiguous matching installations must fail closed"
    );
}

#[tokio::test]
async fn private_discord_nudge_survives_restart_and_posts_once_to_original_guild_for_its_author() {
    let h = Harness::new().await;
    let key = SigningKey::from_bytes(&[7; 32]);
    let settings = |guild: &str| json!({"application_id":"456","guild_id":guild,"public_key":hex::encode(key.verifying_key().to_bytes())});
    let base = h
        .add("alpha", "discord", Some("123"), settings("123"), false)
        .await;
    let target = h
        .add("beta", "discord", Some("789"), settings("789"), true)
        .await;
    let event = InboundEvent {
        connection_id: Some(target.clone()),
        tenant: "forged".into(),
        channel: "discord".into(),
        workspace: "789".into(),
        conversation: "C1".into(),
        message_id: "root".into(),
        thread_root: None,
        author: UserRef {
            id: "U1".into(),
            display_name: "Author".into(),
            is_bot: false,
        },
        text: "Hi team, can I get some help please?".into(),
        links: vec![],
        mentions: vec![],
        is_edit: false,
        received_at: chrono::Utc::now(),
    };
    h.pipeline.clone().process_event(event).await.unwrap();
    h.wait_calls(1).await;
    let sent = h.calls.lock().unwrap()[0].clone();
    assert_eq!(sent.0, format!("Bot bot-{target}"));
    let custom = sent.1["components"][0]["components"][0]["custom_id"]
        .as_str()
        .unwrap();
    assert!(
        custom.len() < 100,
        "long rewrites must keep an actionable Discord button"
    );
    let action_id = custom.rsplit(':').next().unwrap();
    let action = h
        .store
        .get_nudge_action("beta", action_id)
        .await
        .unwrap()
        .unwrap();
    assert!(action.rewrite.len() > 400);
    let restarted = Harness::pipeline(h.store.clone(), h.runtime.clone());
    let router =
        ever_async_server::router(restarted, DigestConfig::default(), AuthConfig::default());
    assert_eq!(
        router
            .clone()
            .oneshot(discord_request(&base, &key, dm_button(&action, "attacker")))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let valid = dm_button(&action, "U1");
    assert_eq!(
        router
            .clone()
            .oneshot(discord_request(&base, &key, valid.clone()))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    h.wait_calls(2).await;
    let posted = h.calls.lock().unwrap()[1].clone();
    assert_eq!(posted.0, format!("Bot bot-{target}"));
    assert_eq!(posted.1["message_reference"]["message_id"], "root");
    assert!(posted.1["content"]
        .as_str()
        .unwrap()
        .starts_with("<@U1> adds context:"));
    assert_eq!(
        router
            .oneshot(discord_request(&base, &key, valid))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        h.calls.lock().unwrap().len(),
        2,
        "a retried callback must not repost the rewrite"
    );
}

#[tokio::test]
async fn private_discord_actions_reject_expiry_cross_tenant_substitution_disable_and_rotation() {
    let h = Harness::new().await;
    let key = SigningKey::from_bytes(&[7; 32]);
    let settings = |guild: &str| json!({"application_id":"456","guild_id":guild,"public_key":hex::encode(key.verifying_key().to_bytes())});
    let base = h
        .add("alpha", "discord", Some("123"), settings("123"), false)
        .await;
    let target = h
        .add("beta", "discord", Some("789"), settings("789"), true)
        .await;
    let action = h.action("beta", &target).await;
    let call = |body: Value| h.router.clone().oneshot(discord_request(&base, &key, body));
    let mut substituted = action.clone();
    substituted.connection_id = base.clone();
    assert_eq!(
        call(dm_button(&substituted, "U1")).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let mut expired = action.clone();
    expired.id = uuid::Uuid::new_v4().to_string();
    expired.expires_at = chrono::Utc::now().timestamp() - 1;
    h.store.save_nudge_action("beta", &expired).await.unwrap();
    assert_eq!(
        call(dm_button(&expired, "U1")).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    h.enable("beta", &target, false).await;
    assert_eq!(
        call(dm_button(&action, "U1")).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    h.enable("beta", &target, true).await;
    assert_eq!(
        call(dm_button(&action, "U1")).await.unwrap().status(),
        StatusCode::UNAUTHORIZED,
        "previous revision must not authorize a new credential snapshot"
    );
    let rotated_action = h.action("beta", &target).await;
    let mut record = h
        .store
        .get_connection("beta", &target)
        .await
        .unwrap()
        .unwrap();
    let revision = record.revision;
    record.revision += 1;
    record.settings["public_key"] = json!(hex::encode(
        SigningKey::from_bytes(&[8; 32]).verifying_key().to_bytes()
    ));
    assert!(h
        .store
        .save_connection("beta", &record, Some(revision), None)
        .await
        .unwrap());
    assert_eq!(
        call(dm_button(&rotated_action, "U1"))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(h.calls.lock().unwrap().is_empty());
}
