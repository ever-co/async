use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use ever_async_auth_oauth::{OAuthConfig, OAuthProvider, ProviderKind};
use ever_async_core::*;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tower::ServiceExt;

struct ProviderFixture {
    unavailable: AtomicBool,
}
#[async_trait]
impl ConnectionFactory for ProviderFixture {
    async fn verify(&self, c: &ResolvedConnection) -> Result<VerifiedConnection> {
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(AsyncError::Connector(
                "upstream-with-sensitive-detail".into(),
            ));
        }
        if c.secrets.get("bot_token") != Some("private-bot-token") {
            return Err(AsyncError::Verification("invalid".into()));
        }
        Ok(VerifiedConnection {
            settings: c.record.settings.clone(),
            workspace: Some("T-provider-verified".into()),
        })
    }
    fn channel(&self, _: &ResolvedConnection) -> Result<Arc<dyn ChannelPlugin>> {
        Err(AsyncError::Config("unused".into()))
    }
    fn connector(
        &self,
        _: &ResolvedConnection,
        _: &ResolveQuery,
    ) -> Result<Arc<dyn ConnectorPlugin>> {
        Err(AsyncError::Config("unused".into()))
    }
}
async fn app() -> (
    Router,
    Arc<OAuthProvider>,
    Arc<dyn Storage>,
    Arc<ProviderFixture>,
) {
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let auth = Arc::new(
        OAuthProvider::new(OAuthConfig::new("https://async.example").with_provider(
            ProviderKind::Google,
            "client",
            "secret",
        ))
        .unwrap(),
    );
    let registry = Arc::new(PluginRegistry::new());
    registry.set_auth(auth.clone());
    let factory = Arc::new(ProviderFixture {
        unavailable: AtomicBool::new(false),
    });
    let cipher =
        ConnectionCipher::from_base64("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
    let runtime = ConnectionRuntime::new(storage.clone(), cipher, factory.clone());
    let pipeline = Pipeline::with_connections(
        registry,
        storage.clone(),
        ChannelPolicy::default(),
        Charter::default(),
        Some(runtime),
    );
    let router = ever_async_server::router_with_sso(
        pipeline,
        DigestConfig::default(),
        AuthConfig {
            mode: AuthMode::Authenticated,
            ..Default::default()
        },
        Some(auth.clone()),
    );
    (router, auth, storage, factory)
}
async fn send(
    app: &Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Value,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(
            request
                .body(if body.is_null() {
                    Body::empty()
                } else {
                    Body::from(body.to_string())
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(
        !text.contains("private-bot-token")
            && !text.contains("private-signing-secret")
            && !text.contains("upstream-with-sensitive-detail"),
        "response leaked credentials or upstream detail"
    );
    (
        status,
        serde_json::from_str(&text).unwrap_or_else(|_| json!({"text":text})),
    )
}
async fn token(
    auth: &OAuthProvider,
    storage: &dyn Storage,
    user: &str,
    tenant: &str,
    role: Role,
) -> String {
    storage
        .upsert_membership(user, &Membership::new(tenant, vec![role]))
        .await
        .unwrap();
    auth.mint_session(Principal::in_tenant(user, tenant, vec![role]))
        .token
}
fn create_body() -> Value {
    json!({"provider":"slack","label":"Support","enabled":true,"settings":{},"secrets":{"bot_token":"private-bot-token","signing_secret":"private-signing-secret"}})
}

async fn saved_policy_connection(
    storage: &dyn Storage,
    tenant: &str,
    provider: &str,
    enabled: bool,
) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    let cipher =
        ConnectionCipher::from_base64("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
    let record = TenantConnection {
        id: id.clone(),
        tenant: tenant.into(),
        provider: provider.into(),
        label: "Policy fixture".into(),
        enabled,
        settings: json!({}),
        workspace: Some(format!("workspace-{id}")),
        revision: 1,
        encrypted_secrets: cipher
            .encrypt(tenant, &id, provider, &ConnectionSecrets::default())
            .unwrap(),
    };
    assert!(storage
        .save_connection(tenant, &record, None, None)
        .await
        .unwrap());
    id
}

#[tokio::test]
async fn managed_policy_routes_reject_foreign_missing_and_nonchat_connections() {
    let (app, auth, storage, _) = app().await;
    let board = token(&auth, storage.as_ref(), "owner", "a", Role::Board).await;
    let foreign = saved_policy_connection(storage.as_ref(), "b", "slack", true).await;
    let gauzy = saved_policy_connection(storage.as_ref(), "a", "gauzy", true).await;
    let missing = uuid::Uuid::new_v4().to_string();
    let policy = serde_json::to_value(ChannelPolicy::default()).unwrap();
    for id in [
        foreign.as_str(),
        gauzy.as_str(),
        &missing,
        "slack",
        "discord",
    ] {
        let path = format!("/api/v1/policies/{id}/C1");
        for method in ["GET", "PUT"] {
            let body = if method == "PUT" {
                policy.clone()
            } else {
                Value::Null
            };
            let (status, _) = send(&app, method, &path, Some(&board), body).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {id}");
        }
        assert!(storage.get_policy("a", id, "C1").await.unwrap().is_none());
    }
    assert!(storage
        .get_policy("b", &foreign, "C1")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn managed_policy_routes_accept_owned_chat_connections_before_enabling() {
    let (app, auth, storage, _) = app().await;
    let operator = token(&auth, storage.as_ref(), "operator", "a", Role::Operator).await;
    let viewer = token(&auth, storage.as_ref(), "viewer", "a", Role::Viewer).await;
    for (provider, enabled) in [("slack", true), ("slack", false), ("discord", false)] {
        let id = saved_policy_connection(storage.as_ref(), "a", provider, enabled).await;
        let path = format!("/api/v1/policies/{id}/C1");
        let (status, body) = send(&app, "GET", &path, Some(&viewer), Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.is_null());
        let policy = ChannelPolicy {
            nudge_delay_secs: 42,
            ..Default::default()
        };
        let body = serde_json::to_value(&policy).unwrap();
        assert_eq!(
            send(&app, "PUT", &path, Some(&viewer), body.clone())
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send(&app, "PUT", &path, Some(&operator), body).await.0,
            StatusCode::NO_CONTENT
        );
        let (status, body) = send(&app, "GET", &path, Some(&viewer), Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_value::<ChannelPolicy>(body).unwrap(),
            policy
        );
        assert_eq!(
            storage.get_policy("a", &id, "C1").await.unwrap(),
            Some(policy)
        );
        assert!(storage
            .get_policy("a", provider, "C1")
            .await
            .unwrap()
            .is_none());
    }
}

#[tokio::test]
async fn connection_routes_enforce_tenant_membership_cas_and_redaction() {
    let (app, auth, storage, factory) = app().await;
    let board = token(&auth, storage.as_ref(), "owner", "a", Role::Board).await;
    let other = token(&auth, storage.as_ref(), "other-owner", "b", Role::Board).await;
    let viewer = token(&auth, storage.as_ref(), "reader", "a", Role::Viewer).await;
    assert_eq!(
        send(&app, "GET", "/api/v1/connections", None, Value::Null)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(
            &app,
            "POST",
            "/api/v1/connections",
            Some(&viewer),
            create_body()
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (status, created) = send(
        &app,
        "POST",
        "/api/v1/connections",
        Some(&board),
        create_body(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["workspace"], "T-provider-verified");
    assert!(created.get("encrypted_secrets").is_none());
    assert_eq!(created["credentials_configured"], true);
    let id = created["id"].as_str().unwrap();
    let path = format!("/api/v1/connections/{id}");
    assert_eq!(
        send(
            &app,
            "GET",
            "/api/v1/connections",
            Some(&viewer),
            Value::Null
        )
        .await
        .1["connections"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(send(
        &app,
        "GET",
        "/api/v1/connections",
        Some(&other),
        Value::Null
    )
    .await
    .1["connections"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(
        send(
            &app,
            "PUT",
            &path,
            Some(&other),
            json!({"revision":1,"enabled":false})
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            &app,
            "POST",
            &format!("{path}/test"),
            Some(&other),
            json!({})
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            &app,
            "POST",
            "/api/v1/connections",
            Some(&other),
            create_body()
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert!(storage.list_connections("b").await.unwrap().is_empty());
    let (status, updated) = send(
        &app,
        "PUT",
        &path,
        Some(&board),
        json!({"revision":1,"label":"Changed"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["revision"], 2);
    assert_eq!(
        send(
            &app,
            "PUT",
            &path,
            Some(&board),
            json!({"revision":1,"enabled":false})
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    factory.unavailable.store(true, Ordering::SeqCst);
    assert_eq!(
        send(
            &app,
            "POST",
            &format!("{path}/test"),
            Some(&board),
            json!({})
        )
        .await
        .0,
        StatusCode::BAD_GATEWAY
    );
    assert_eq!(
        send(
            &app,
            "PUT",
            &path,
            Some(&board),
            json!({"revision":2,"enabled":false})
        )
        .await
        .0,
        StatusCode::OK
    );
    assert!(
        !storage
            .get_connection("a", id)
            .await
            .unwrap()
            .unwrap()
            .enabled
    );
    storage
        .upsert_membership("owner", &Membership::new("a", vec![Role::Viewer]))
        .await
        .unwrap();
    assert_eq!(
        send(
            &app,
            "PUT",
            &path,
            Some(&board),
            json!({"revision":3,"label":"Attempt"})
        )
        .await
        .0,
        StatusCode::FORBIDDEN,
        "old Board session must not retain write authority"
    );
}

#[tokio::test]
async fn secret_fields_and_cross_tenant_gauzy_sources_are_rejected() {
    let (app, auth, storage, _) = app().await;
    let board = token(&auth, storage.as_ref(), "owner", "a", Role::Board).await;
    let mut input = create_body();
    input["settings"] = json!({"bot_token":"private-bot-token"});
    assert_eq!(
        send(&app, "POST", "/api/v1/connections", Some(&board), input)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let mut input = create_body();
    input["tenant"] = json!("b");
    assert_eq!(
        send(&app, "POST", "/api/v1/connections", Some(&board), input)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let input = json!({"provider":"gauzy","label":"Gauzy","settings":{"source_connection_ids":["outside-tenant"]},"secrets":{"api_key":"public-id","api_secret":"credential"}});
    assert_eq!(
        send(&app, "POST", "/api/v1/connections", Some(&board), input)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn connection_reads_reject_a_session_without_current_membership() {
    let (app, auth, storage, _) = app().await;
    let viewer = token(&auth, storage.as_ref(), "viewer", "a", Role::Viewer).await;
    assert_eq!(
        send(
            &app,
            "GET",
            "/api/v1/connections",
            Some(&viewer),
            Value::Null
        )
        .await
        .0,
        StatusCode::OK
    );
    storage
        .upsert_membership("viewer", &Membership::new("a", vec![]))
        .await
        .unwrap();
    assert_eq!(
        send(
            &app,
            "GET",
            "/api/v1/connections",
            Some(&viewer),
            Value::Null
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let departed = auth.mint_session(Principal::in_tenant(
        "departed-member",
        "a",
        vec![Role::Board],
    ));
    assert_eq!(
        send(
            &app,
            "GET",
            "/api/v1/connections",
            Some(&departed.token),
            Value::Null
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn tenant_creation_returns_a_working_session_and_uses_current_membership() {
    let (app, auth, storage, _) = app().await;
    let user = token(&auth, storage.as_ref(), "person", "first", Role::Viewer).await;
    let details = json!({"slug":"new-team","display_name":"New team"});
    assert_eq!(
        send(&app, "POST", "/api/v1/tenants", None, details.clone())
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let (status, created) = send(
        &app,
        "POST",
        "/api/v1/tenants",
        Some(&user),
        details.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["principal"]["roles"], json!(["board"]));
    let active = created["principal"]["tenant"].as_str().unwrap();
    let issued = created["token"].as_str().unwrap();
    assert_eq!(
        send(&app, "GET", "/api/v1/auth/me", Some(issued), Value::Null)
            .await
            .1["tenant"],
        active
    );
    assert_eq!(
        send(&app, "POST", "/api/v1/tenants", Some(&user), details)
            .await
            .0,
        StatusCode::CONFLICT
    );
    let (_, switched) = send(
        &app,
        "POST",
        "/api/v1/auth/switch-tenant",
        Some(&user),
        json!({"tenant":active}),
    )
    .await;
    assert_eq!(
        switched["principal"]["tenant"], active,
        "old session may discover a newly owned tenant from storage"
    );
    storage
        .upsert_membership("person", &Membership::new(active, vec![Role::Viewer]))
        .await
        .unwrap();
    assert_eq!(
        send(
            &app,
            "POST",
            "/api/v1/auth/switch-tenant",
            Some(issued),
            json!({"tenant":active})
        )
        .await
        .1["principal"]["roles"],
        json!(["viewer"])
    );
}
