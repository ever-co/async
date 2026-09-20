//! The browser SSO flow and tenant switching, driven through the real router.
//!
//! Everything here uses a genuine [`OAuthProvider`] built with fake client
//! credentials: the crate needs no network to mint a state, build an authorize
//! URL, refuse a callback or issue a session, so the only part not exercised is
//! the code-for-token round trip to Slack or Google themselves. That is
//! deliberate — the parts a *server* can get wrong (a route that does not
//! exist, a 500 where a redirect belongs, a tenant taken from a request body)
//! are all here.
//!
//! The provider is registered twice on purpose, exactly as a real deployment
//! wires it: once in the plugin registry, so the sessions it mints authenticate
//! later requests, and once as the router's SSO provider, so there is something
//! to mint them with.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;

use ever_async_core::{
    AuthConfig, AuthMode, ChannelPolicy, Charter, DigestConfig, Membership, MemoryStorage,
    Pipeline, PluginRegistry, Principal, Role, Storage,
};
use ever_async_server::OAuthProvider;

/// Base URL every callback is built from — the one the provider was configured
/// with, not one a request may name.
const BASE_URL: &str = "https://async.ever.co";

// ─── Harness ─────────────────────────────────────────────────────────────

/// An OAuth provider with Slack (no PKCE upstream) and Google (PKCE) enabled,
/// and no domain allowlist — the SaaS shape.
fn oauth_provider() -> Arc<OAuthProvider> {
    let section: ever_async_core::PluginSection = ever_async_core::toml::from_str(
        r#"
        base_url = "https://async.ever.co"

        [slack]
        client_id = "1234.5678"
        client_secret_env = "EVERASYNC_TEST_SERVER_SLACK_SECRET"

        [google]
        client_id = "google-client-id"
        client_secret_env = "EVERASYNC_TEST_SERVER_GOOGLE_SECRET"
        "#,
    )
    .expect("section parses");
    std::env::set_var("EVERASYNC_TEST_SERVER_SLACK_SECRET", "slack-test-secret");
    std::env::set_var("EVERASYNC_TEST_SERVER_GOOGLE_SECRET", "google-test-secret");
    Arc::new(OAuthProvider::from_config(&section).expect("provider builds"))
}

/// The whole server, with SSO wired the way a real deployment wires it.
fn build(mode: AuthMode, oauth: Option<Arc<OAuthProvider>>) -> (Router, Arc<dyn Storage>) {
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let registry = PluginRegistry::new();
    if let Some(provider) = oauth.clone() {
        registry.set_auth(provider);
    }
    let pipeline = Pipeline::new(
        Arc::new(registry),
        Arc::clone(&storage),
        ChannelPolicy::default(),
        Charter::default(),
    );
    let router = ever_async_server::router_with_sso(
        pipeline,
        DigestConfig::default(),
        AuthConfig {
            mode,
            ..AuthConfig::default()
        },
        oauth,
    );
    (router, storage)
}

/// The ordinary SSO deployment: authentication enforced, SSO available.
fn sso_server() -> (Router, Arc<OAuthProvider>, Arc<dyn Storage>) {
    let provider = oauth_provider();
    let (router, storage) = build(AuthMode::Authenticated, Some(Arc::clone(&provider)));
    (router, provider, storage)
}

async fn send(app: &Router, request: Request<Body>) -> Response {
    app.clone().oneshot(request).await.expect("router oneshot")
}

async fn get(app: &Router, path: &str) -> Response {
    send(
        app,
        Request::get(path).body(Body::empty()).expect("request"),
    )
    .await
}

async fn post_json(app: &Router, path: &str, token: Option<&str>, body: Value) -> Response {
    let mut builder = Request::post(path).header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    send(
        app,
        builder
            .body(Body::from(body.to_string()))
            .expect("build request"),
    )
    .await
}

async fn read_body(response: Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("read body");
    String::from_utf8(bytes.to_vec()).expect("body is utf-8")
}

fn location(response: &Response) -> String {
    response
        .headers()
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

/// Decoded `k=v` pairs of a URL's query string.
fn query_pairs(url: &str) -> Vec<(String, String)> {
    let Some((_, query)) = url.split_once('?') else {
        return Vec::new();
    };
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| {
            let decoded = urlencoding::decode(value).expect("valid percent-encoding");
            (key.to_string(), decoded.into_owned())
        })
        .collect()
}

fn param(url: &str, key: &str) -> Option<String> {
    query_pairs(url)
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

/// The `#…` half of a redirect back to the dashboard.
fn fragment(url: &str) -> String {
    url.split_once('#')
        .map(|(_, fragment)| fragment.to_string())
        .unwrap_or_default()
}

// ─── Starting a login ────────────────────────────────────────────────────

/// The route the dashboard's "Continue with …" button links to. It must be a
/// redirect the browser can follow, and it must carry the two things that make
/// the round trip unforgeable.
#[tokio::test]
async fn start_redirects_to_the_provider_with_state_and_pkce() {
    let (app, _provider, _storage) = sso_server();

    // Google supports PKCE, so its authorize URL carries a challenge.
    let response = get(&app, "/api/v1/auth/oauth/google/start").await;
    assert_eq!(response.status(), StatusCode::FOUND);
    let url = location(&response);
    assert!(
        url.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"),
        "should redirect to Google, got: {url}"
    );

    let state = param(&url, "state").expect("an authorize URL must carry a state");
    assert_eq!(state.len(), 64, "32 bytes of hex: {state}");
    assert!(state.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(
        param(&url, "code_challenge_method").as_deref(),
        Some("S256"),
        "PKCE must be requested where the provider supports it: {url}"
    );
    assert_eq!(
        param(&url, "code_challenge").map(|c| c.len()),
        Some(43),
        "an S256 challenge is 43 base64url characters: {url}"
    );

    // The callback is built from the configured base_url, never from anything
    // the request said — that is what stops a code being redeemed elsewhere.
    assert_eq!(
        param(&url, "redirect_uri"),
        Some(format!("{BASE_URL}/api/v1/auth/oauth/google/callback")),
    );
    assert!(!url.contains("client_secret"), "leaked a secret: {url}");
    assert!(!url.contains("test-secret"), "leaked a secret: {url}");

    // Slack's OpenID Connect does not take PKCE, so none is sent — but the
    // state, which is what actually defeats replay, always is.
    let response = get(&app, "/api/v1/auth/oauth/slack/start").await;
    assert_eq!(response.status(), StatusCode::FOUND);
    let url = location(&response);
    assert!(url.starts_with("https://slack.com/openid/connect/authorize?"));
    assert!(param(&url, "state").is_some());
    assert!(param(&url, "code_challenge").is_none());
}

/// Two clicks are two logins: a state is single-use, so it must never repeat.
#[tokio::test]
async fn every_start_mints_a_fresh_state() {
    let (app, _provider, _storage) = sso_server();
    let first = param(
        &location(&get(&app, "/api/v1/auth/oauth/google/start").await),
        "state",
    );
    let second = param(
        &location(&get(&app, "/api/v1/auth/oauth/google/start").await),
        "state",
    );
    assert!(first.is_some());
    assert_ne!(first, second);
}

/// A provider nobody configured has no button, so it has no route. 404 — not a
/// 500, and not a redirect that pretends a login is underway.
#[tokio::test]
async fn an_unknown_or_disabled_provider_is_404() {
    let (app, _provider, _storage) = sso_server();

    for id in [
        // Real ids the crate knows, but not enabled in this deployment.
        "github", "discord", // Not a provider at all.
        "gitlab", "nonsense", "SLACK%20",
    ] {
        for route in ["start", "callback"] {
            let response = get(&app, &format!("/api/v1/auth/oauth/{id}/{route}")).await;
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "/api/v1/auth/oauth/{id}/{route} should be 404"
            );
        }
    }
}

/// Sign-in has to work before there is anything to sign in with.
#[tokio::test]
async fn the_sso_routes_are_public() {
    let (app, _provider, _storage) = sso_server();

    // No credential, and the deployment enforces authentication everywhere else.
    let response = get(&app, "/api/v1/auth/oauth/google/start").await;
    assert_eq!(response.status(), StatusCode::FOUND);
    let response = get(&app, "/api/v1/auth/oauth/google/callback?code=x&state=y").await;
    assert_ne!(response.status(), StatusCode::UNAUTHORIZED);

    // The neighbour is not public: it re-issues a session, so it needs one.
    let response = post_json(
        &app,
        "/api/v1/auth/switch-tenant",
        None,
        json!({"tenant": "acme"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

/// A deployment with no `[auth.providers.oauth]` section mounts none of this,
/// so there is nothing to probe.
#[tokio::test]
async fn without_a_provider_there_are_no_sso_routes() {
    let (app, _storage) = build(AuthMode::LocalTrusted, None);
    for path in [
        "/api/v1/auth/oauth/google/start",
        "/api/v1/auth/oauth/google/callback?code=x&state=y",
    ] {
        let response = get(&app, path).await;
        assert_ne!(
            response.status(),
            StatusCode::FOUND,
            "{path} must not redirect on a server with no SSO"
        );
    }
}

// ─── Finishing a login ───────────────────────────────────────────────────

/// The failure this test exists for: a callback whose `state` this server never
/// issued (a replay, a forgery, an expired login) is a redirect back to the
/// dashboard carrying one bare code — **not** a 500, and not a sentence saying
/// which check refused.
#[tokio::test]
async fn a_callback_with_a_bad_state_redirects_with_a_generic_error() {
    let (app, _provider, _storage) = sso_server();

    let response = get(
        &app,
        "/api/v1/auth/oauth/google/callback?code=made-up-code&state=made-up-state",
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::FOUND,
        "a browser mid-sign-in must be sent somewhere it can render"
    );
    let url = location(&response);
    assert_eq!(url, "/#error=unauthorized");
    assert!(url.starts_with("/#"), "the dashboard reads the fragment");

    let body = read_body(response).await;
    for leak in ["made-up-code", "made-up-state", "state", "expired", "email"] {
        assert!(
            !url.contains(leak) && !body.contains(leak),
            "the refusal leaked `{leak}`: {url} {body}"
        );
    }
}

/// A state that *was* issued but comes back to a different provider is the same
/// generic refusal: a state is bound to the login it started.
#[tokio::test]
async fn a_state_cannot_be_replayed_against_another_provider() {
    let (app, _provider, _storage) = sso_server();
    let state = param(
        &location(&get(&app, "/api/v1/auth/oauth/google/start").await),
        "state",
    )
    .expect("state");

    let response = get(
        &app,
        &format!("/api/v1/auth/oauth/slack/callback?code=c&state={state}"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(location(&response), "/#error=unauthorized");
}

/// Someone who declines at the consent screen has not failed anything, and a
/// callback with neither a code nor a state is a malformed request. Both land
/// back on the dashboard rather than on an error page.
#[tokio::test]
async fn a_declined_or_malformed_callback_lands_back_on_the_dashboard() {
    let (app, _provider, _storage) = sso_server();

    let response = get(
        &app,
        "/api/v1/auth/oauth/google/callback?error=access_denied&error_description=user+said+no",
    )
    .await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(location(&response), "/#error=access_denied");

    let response = get(&app, "/api/v1/auth/oauth/google/callback").await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(location(&response), "/#error=invalid_request");

    // Half a callback is still not a callback.
    let response = get(&app, "/api/v1/auth/oauth/google/callback?code=only").await;
    assert_eq!(location(&response), "/#error=invalid_request");
}

/// Whatever the outcome, a sign-in redirect is never cached: the successful one
/// carries a session token in its fragment.
#[tokio::test]
async fn sign_in_redirects_are_never_cached() {
    let (app, _provider, _storage) = sso_server();
    for path in [
        "/api/v1/auth/oauth/google/start",
        "/api/v1/auth/oauth/google/callback?code=x&state=y",
    ] {
        let response = get(&app, path).await;
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store"),
            "{path}"
        );
    }
}

// ─── What the dashboard is told ──────────────────────────────────────────

#[tokio::test]
async fn auth_mode_lists_the_sso_providers() {
    let (app, _provider, _storage) = sso_server();
    let response = get(&app, "/api/v1/auth/mode").await;
    assert_eq!(response.status(), StatusCode::OK);
    let mode: Value = serde_json::from_str(&read_body(response).await).expect("mode is json");

    assert_eq!(
        mode["sso_providers"],
        json!([
            { "id": "slack", "name": "Slack" },
            { "id": "google", "name": "Google" },
        ]),
        "one button per enabled provider, in the crate's stable order"
    );
    assert_eq!(mode["mode"], "authenticated");
    // The OAuth provider signs people in by redirect, not with a password form.
    assert_eq!(mode["supports_login"], json!(false));
    assert_eq!(mode["provider"], "oauth");

    // The list names login buttons and nothing else — no user, no domain.
    let body = mode.to_string();
    assert!(!body.contains("secret"), "leaked: {body}");
    assert!(!body.contains("client_id"), "leaked: {body}");
}

/// `/auth/me` is what the switcher reads, so the principal it returns has to
/// carry the tenant *and* every membership — not just the active one.
#[tokio::test]
async fn me_returns_the_tenant_and_every_membership() {
    let (app, provider, _storage) = sso_server();
    let session = provider.mint_session(
        Principal::in_tenant("google:1", "acme", vec![Role::Operator]).with_memberships(vec![
            Membership::new("acme", vec![Role::Operator]),
            Membership::new("globex", vec![Role::Viewer]),
        ]),
    );

    let response = send(
        &app,
        Request::get("/api/v1/auth/me")
            .header(header::AUTHORIZATION, format!("Bearer {}", session.token))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let me: Value = serde_json::from_str(&read_body(response).await).expect("me is json");

    assert_eq!(me["user_id"], "google:1");
    assert_eq!(me["tenant"], "acme");
    assert_eq!(me["roles"], json!(["operator"]));
    assert_eq!(
        me["memberships"],
        json!([
            { "tenant": "acme", "tenant_name": "acme", "roles": ["operator"] },
            { "tenant": "globex", "tenant_name": "globex", "roles": ["viewer"] },
        ])
    );
}

// ─── Switching tenant ────────────────────────────────────────────────────

/// The happy path, and the two things that must be true afterwards: the new
/// session is bound to the new tenant with the roles held *there*, and it
/// really works as a credential.
#[tokio::test]
async fn switching_to_a_tenant_you_belong_to_re_issues_the_session() {
    let (app, provider, storage) = sso_server();
    storage
        .upsert_membership("google:1", &Membership::new("acme", vec![Role::Board]))
        .await
        .unwrap();
    storage
        .upsert_membership("google:1", &Membership::new("globex", vec![Role::Viewer]))
        .await
        .unwrap();
    let session = provider.mint_session(
        Principal::in_tenant("google:1", "acme", vec![Role::Board]).with_memberships(vec![
            Membership::new("acme", vec![Role::Board]),
            // A different, lower standing in the other tenant.
            Membership::new("globex", vec![Role::Viewer]),
        ]),
    );

    let response = post_json(
        &app,
        "/api/v1/auth/switch-tenant",
        Some(&session.token),
        json!({ "tenant": "globex" }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let issued: Value = serde_json::from_str(&read_body(response).await).expect("session is json");

    let token = issued["token"].as_str().expect("a new token");
    assert_ne!(token, session.token, "switching must re-issue the session");
    assert_eq!(issued["principal"]["tenant"], "globex");
    assert_eq!(
        issued["principal"]["roles"],
        json!(["viewer"]),
        "the roles must be the ones held in the tenant switched *to*"
    );
    assert_eq!(
        issued["principal"]["memberships"].as_array().map(Vec::len),
        Some(2),
        "the switcher still needs somewhere to switch back to"
    );

    // The new token is a working credential, and it carries the new tenant.
    let response = send(
        &app,
        Request::get("/api/v1/auth/me")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let me: Value = serde_json::from_str(&read_body(response).await).expect("me is json");
    assert_eq!(me["tenant"], "globex");
    assert_eq!(me["roles"], json!(["viewer"]));
}

/// **The security test.** A tenant is the one thing a client may name on this
/// route, so naming someone else's must buy nothing: 403, no session, and no
/// hint that the tenant exists at all.
#[tokio::test]
async fn switching_to_a_tenant_you_do_not_belong_to_is_403() {
    let (app, provider, storage) = sso_server();
    // A real, populated tenant belonging to somebody else.
    storage
        .set_charter(
            "globex",
            &Charter {
                rules: vec!["Globex only.".to_string()],
            },
        )
        .await
        .expect("charter");

    let session = provider.mint_session(
        Principal::in_tenant("google:1", "acme", vec![Role::Board])
            .with_memberships(vec![Membership::new("acme", vec![Role::Board])]),
    );

    for tenant in ["globex", "default", "", "acme "] {
        let response = post_json(
            &app,
            "/api/v1/auth/switch-tenant",
            Some(&session.token),
            json!({ "tenant": tenant }),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "switching to `{tenant}` must be refused"
        );
        let body = read_body(response).await;
        assert_eq!(body, r#"{"error":"forbidden"}"#);
        assert!(
            !body.contains("token") && !body.contains("Globex"),
            "a refusal must not leak the other tenant: {body}"
        );
    }

    // And the caller's own session is untouched by the attempt.
    let response = send(
        &app,
        Request::get("/api/v1/auth/me")
            .header(header::AUTHORIZATION, format!("Bearer {}", session.token))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    let me: Value = serde_json::from_str(&read_body(response).await).expect("me is json");
    assert_eq!(me["tenant"], "acme");
}

/// Switching without a credential cannot work: there is no session to re-issue,
/// and the body is not allowed to become one.
#[tokio::test]
async fn switching_anonymously_is_401_not_a_new_session() {
    let (app, _provider, _storage) = sso_server();
    let response = post_json(
        &app,
        "/api/v1/auth/switch-tenant",
        None,
        json!({ "tenant": "acme" }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(read_body(response).await, r#"{"error":"unauthorized"}"#);
}

/// With authentication off every caller is the local board principal in the
/// single implicit tenant. It may "switch" to the tenant it is already in and
/// nowhere else — the same rule, with a membership list of one.
#[tokio::test]
async fn local_trusted_can_only_switch_to_its_own_implicit_tenant() {
    let provider = oauth_provider();
    let (app, _storage) = build(AuthMode::LocalTrusted, Some(Arc::clone(&provider)));

    let response = post_json(
        &app,
        "/api/v1/auth/switch-tenant",
        None,
        json!({ "tenant": ever_async_core::DEFAULT_TENANT }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let response = post_json(
        &app,
        "/api/v1/auth/switch-tenant",
        None,
        json!({ "tenant": "someone-elses-tenant" }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

// ─── The handoff shape ───────────────────────────────────────────────────

/// The dashboard's `takeOAuthHandoff` reads the URL fragment. A fragment is
/// never sent to a server, so the token stays out of access logs and `Referer`
/// headers — the mistake `docs/integrations/gauzy-sso.md` refuses to copy.
///
/// The success path needs a real identity provider, so this asserts the
/// property on the shape both redirects share: everything after the dashboard
/// root is a fragment, and nothing is ever a query string.
#[tokio::test]
async fn the_handoff_uses_a_fragment_and_never_a_query_string() {
    let (app, _provider, _storage) = sso_server();
    for path in [
        "/api/v1/auth/oauth/google/callback?code=x&state=y",
        "/api/v1/auth/oauth/google/callback?error=access_denied",
    ] {
        let url = location(&get(&app, path).await);
        assert!(url.starts_with("/#"), "{url}");
        assert!(!url.contains('?'), "a token must never ride a query: {url}");
        assert!(!fragment(&url).is_empty(), "{url}");
    }
}
