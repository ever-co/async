//! Real OAuth sessions coexist with explicitly scoped machine credentials.
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use ever_async_auth_oauth::{OAuthConfig, OAuthProvider, ProviderKind};
use ever_async_auth_token::TokenAuthProvider;
use ever_async_core::{
    AuthConfig, AuthMode, ChannelPolicy, Charter, DigestConfig, MemoryStorage, Pipeline,
    PluginRegistry, Principal, Role,
};
use tower::ServiceExt;

const MACHINE: &str = "metrics-only-secret";
const ROTATED: &str = "rotated-metrics-secret";

fn machine_auth(secret: &str) -> Arc<TokenAuthProvider> {
    // Even an accidentally broad role in this separate list must not grant
    // any tenant or account access.
    Arc::new(TokenAuthProvider::from_token_list(&format!("scraper:board:{secret}")).unwrap())
}

fn server(machine: Option<&str>) -> (Router, Arc<PluginRegistry>, Arc<OAuthProvider>) {
    let oauth = Arc::new(
        OAuthProvider::new(
            OAuthConfig::new("https://async.example.test").with_provider(
                ProviderKind::Google,
                "test-client",
                "test-secret",
            ),
        )
        .unwrap(),
    );
    let registry = Arc::new(PluginRegistry::new());
    registry.set_auth(oauth.clone());
    if let Some(secret) = machine {
        registry.set_metrics_auth(machine_auth(secret));
    }
    let pipeline = Pipeline::new(
        registry.clone(),
        Arc::new(MemoryStorage::new()),
        ChannelPolicy::default(),
        Charter::default(),
    );
    (
        ever_async_server::router_with_sso(
            pipeline,
            DigestConfig::default(),
            AuthConfig {
                mode: AuthMode::Authenticated,
                ..AuthConfig::default()
            },
            Some(oauth.clone()),
        ),
        registry,
        oauth,
    )
}

fn bearer(method: &str, path: &str, token: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap()
}

async fn status(app: &Router, request: Request<Body>) -> StatusCode {
    app.clone().oneshot(request).await.unwrap().status()
}

#[tokio::test]
async fn metrics_machine_token_coexists_with_real_oauth_sessions() {
    let (app, _, oauth) = server(Some(MACHINE));
    for method in ["GET", "HEAD"] {
        assert_eq!(
            status(&app, bearer(method, "/metrics", MACHINE)).await,
            StatusCode::OK
        );
    }
    let session = oauth.mint_session(Principal::in_tenant("alice", "acme", vec![Role::Board]));
    assert_eq!(
        status(&app, bearer("GET", "/api/v1/auth/me", &session.token)).await,
        StatusCode::OK
    );
    assert_eq!(
        status(&app, bearer("GET", "/metrics", &session.token)).await,
        StatusCode::OK
    );
    oauth.revoke_session(&session.token);
    assert_eq!(
        status(&app, bearer("GET", "/metrics", &session.token)).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        status(&app, bearer("GET", "/metrics", MACHINE)).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn metrics_machine_token_has_no_tenant_or_account_route_access() {
    let (app, _, _) = server(Some(MACHINE));
    for (method, path) in [
        ("GET", "/api/v1/status"),
        ("GET", "/api/v1/auth/me"),
        ("GET", "/api/v1/charter"),
        ("PUT", "/api/v1/charter"),
        ("POST", "/api/v1/tenants"),
        ("POST", "/api/v1/auth/switch-tenant"),
        ("POST", "/api/v1/digest/send"),
    ] {
        assert_eq!(
            status(&app, bearer(method, path, MACHINE)).await,
            StatusCode::UNAUTHORIZED,
            "{method} {path}"
        );
    }
    for path in ["/metrics/", "/metrics/anything", "/api/v1/metrics"] {
        assert_ne!(
            status(&app, bearer("GET", path, MACHINE)).await,
            StatusCode::OK,
            "{path}"
        );
    }
    assert_ne!(
        status(&app, bearer("POST", "/metrics", MACHINE)).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn metrics_machine_token_requires_bearer_and_invalid_tokens_stay_opaque() {
    let (app, _, _) = server(Some(MACHINE));
    let requests = [
        Request::get("/metrics").body(Body::empty()).unwrap(),
        Request::get(format!("/metrics?token={MACHINE}"))
            .body(Body::empty())
            .unwrap(),
        Request::get("/metrics")
            .header(header::COOKIE, format!("everasync_session={MACHINE}"))
            .body(Body::empty())
            .unwrap(),
        bearer("GET", "/metrics", "invalid-machine-token"),
    ];
    for request in requests {
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(response.headers().contains_key(header::WWW_AUTHENTICATE));
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&body[..], br#"{"error":"unauthorized"}"#);
    }
}

#[tokio::test]
async fn metrics_machine_token_rotation_revokes_the_old_credential() {
    let (app, registry, oauth) = server(Some(MACHINE));
    assert_eq!(
        status(&app, bearer("GET", "/metrics", MACHINE)).await,
        StatusCode::OK
    );
    // A fresh verifier models the credential snapshot loaded after restart.
    registry.set_metrics_auth(machine_auth(ROTATED));
    assert_eq!(
        status(&app, bearer("GET", "/metrics", MACHINE)).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        status(&app, bearer("GET", "/metrics", ROTATED)).await,
        StatusCode::OK
    );
    let session = oauth.mint_session(Principal::in_tenant("alice", "acme", vec![Role::Viewer]));
    assert_eq!(
        status(&app, bearer("GET", "/api/v1/auth/me", &session.token)).await,
        StatusCode::OK
    );
    let (without_opt_in, _, _) = server(None);
    assert_eq!(
        status(&without_opt_in, bearer("GET", "/metrics", ROTATED)).await,
        StatusCode::UNAUTHORIZED
    );
}
