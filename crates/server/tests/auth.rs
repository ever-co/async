//! Authentication and authorization enforced at the HTTP boundary.
//!
//! Every test here drives the real router through `oneshot`, with a stub
//! [`AuthProvider`] standing in for a real one. Two things are under test and
//! they pull in opposite directions:
//!
//! - with `mode = "authenticated"` and a provider registered, everything
//!   outside the public allowlist needs a credential and the right role;
//! - with the shipped defaults, nothing changes at all — that half is covered
//!   by every other test in this crate, plus
//!   [`defaults_leave_the_api_wide_open`] here, which states it outright.
//!
//! The stub's rejection message is deliberately full of things a response must
//! never carry (the word "expired", the user id, the presented token), so
//! [`a_rejection_never_says_why`] can prove none of it reaches the wire.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;

use ever_async_core::{
    async_trait, AsyncError, AuthConfig, AuthMode, AuthProvider, ChannelPolicy, Charter,
    Credential, DigestConfig, IssuedSession, MemoryStorage, Pipeline, PluginInfo, PluginKind,
    PluginRegistry, Principal, Result, Role,
};

/// The one API token the stub accepts.
const GOOD_TOKEN: &str = "stub-good-token";
/// A syntactically fine token the stub rejects.
const BAD_TOKEN: &str = "stub-wrong-token";
/// Tokens the stub's `login` mints start with this.
const SESSION_PREFIX: &str = "stub-session-";
/// The user id every stub principal carries. Must never appear in a response.
const USER_ID: &str = "ada@example.test";
const LOGIN_USER: &str = "ada";
const LOGIN_PASSWORD: &str = "correct horse battery staple";

// ─── The stub provider ───────────────────────────────────────────────────

struct StubAuth {
    /// Role handed to every principal this stub verifies.
    role: Role,
    /// Whether the stub claims to issue sessions.
    sessions: bool,
}

impl StubAuth {
    /// Ready to hand to `PluginRegistry::set_auth`.
    fn arc(role: Role, sessions: bool) -> Arc<dyn AuthProvider> {
        Arc::new(Self { role, sessions })
    }
}

#[async_trait]
impl AuthProvider for StubAuth {
    fn info(&self) -> PluginInfo {
        PluginInfo::new("stub", "Stub Auth", "0.0.0", PluginKind::Auth)
    }

    async fn authenticate(&self, credential: &Credential) -> Result<Principal> {
        let token = match credential {
            Credential::Bearer(token) | Credential::Cookie(token) => token.as_str(),
            Credential::Basic { .. } => {
                return Err(AsyncError::Unauthorized("basic is not supported".into()))
            }
        };
        if token == GOOD_TOKEN || token.starts_with(SESSION_PREFIX) {
            return Ok(Principal::new(USER_ID, vec![self.role]));
        }
        // Everything a real provider might be tempted to hand back, and that
        // the HTTP layer must swallow: the failure mode, the account, and the
        // credential itself.
        Err(AsyncError::Unauthorized(format!(
            "session for {USER_ID} expired at 2026-01-01T00:00:00Z (presented `{token}`)"
        )))
    }

    async fn login(&self, user: &str, password: &str) -> Result<IssuedSession> {
        if user == LOGIN_USER && password == LOGIN_PASSWORD {
            return Ok(IssuedSession {
                token: format!("{SESSION_PREFIX}{user}"),
                principal: Principal::new(USER_ID, vec![self.role]),
                expires_at: None,
            });
        }
        Err(AsyncError::Unauthorized(format!(
            "no such user `{user}`, or the password was wrong"
        )))
    }

    fn supports_login(&self) -> bool {
        self.sessions
    }
}

// ─── Harness ─────────────────────────────────────────────────────────────

fn build(mode: AuthMode, provider: Option<Arc<dyn AuthProvider>>) -> Router {
    let registry = PluginRegistry::new();
    if let Some(provider) = provider {
        registry.set_auth(provider);
    }
    let pipeline = Pipeline::new(
        Arc::new(registry),
        Arc::new(MemoryStorage::new()),
        ChannelPolicy::default(),
        Charter::default(),
    );
    ever_async_server::router(
        pipeline,
        DigestConfig::default(),
        AuthConfig {
            mode,
            ..AuthConfig::default()
        },
    )
}

/// A gated server whose one valid token resolves to `role`.
fn guarded(role: Role) -> Router {
    build(AuthMode::Authenticated, Some(StubAuth::arc(role, true)))
}

fn anonymous_get(path: &str) -> Request<Body> {
    Request::get(path)
        .body(Body::empty())
        .expect("build request")
}

fn get_as(path: &str, token: &str) -> Request<Body> {
    Request::get(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("build request")
}

fn json_request(method: &str, path: &str, token: Option<&str>, body: Value) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    builder
        .body(Body::from(body.to_string()))
        .expect("build request")
}

async fn send(app: &Router, request: Request<Body>) -> Response {
    app.clone().oneshot(request).await.expect("router oneshot")
}

async fn read_body(response: Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("read body");
    String::from_utf8(bytes.to_vec()).expect("body is utf-8")
}

/// Status + body in one go, for the many assertions that want both.
async fn call(app: &Router, request: Request<Body>) -> (StatusCode, String) {
    let response = send(app, request).await;
    (response.status(), read_body(response).await)
}

// ─── Default deployment: nothing changes ─────────────────────────────────

/// The whole point of the feature being optional. No provider, default mode:
/// the API answers exactly as it did before auth existed, and the implicit
/// caller is the local board principal.
#[tokio::test]
async fn defaults_leave_the_api_wide_open() {
    let app = build(AuthMode::LocalTrusted, None);

    let (status, _) = call(&app, anonymous_get("/api/v1/status")).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(&app, anonymous_get("/metrics")).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = call(&app, anonymous_get("/api/v1/auth/me")).await;
    assert_eq!(status, StatusCode::OK);
    let me: Value = serde_json::from_str(&body).expect("me is json");
    assert_eq!(me["user_id"], "local");
    assert_eq!(me["roles"], json!(["board"]));

    let (status, body) = call(&app, anonymous_get("/api/v1/auth/mode")).await;
    assert_eq!(status, StatusCode::OK);
    let mode: Value = serde_json::from_str(&body).expect("mode is json");
    assert_eq!(
        mode,
        json!({
            "mode": "local_trusted",
            "supports_login": false,
            "provider": null,
            // Present and empty, never absent: no SSO configured means no
            // buttons, and the sign-in screen is the credential field alone.
            "sso_providers": [],
            "connections_enabled": false,
            "supports_tenant_creation": false,
        }),
        "with nothing configured the dashboard must be told not to ask for a login"
    );
}

/// A registered provider with `mode = "local_trusted"` still enforces nothing:
/// the mode is the switch, the provider is only the mechanism.
#[tokio::test]
async fn a_provider_alone_does_not_turn_authentication_on() {
    let app = build(
        AuthMode::LocalTrusted,
        Some(StubAuth::arc(Role::Viewer, true)),
    );
    let (status, _) = call(&app, anonymous_get("/api/v1/status")).await;
    assert_eq!(status, StatusCode::OK);
}

/// The inverse, and the uncomfortable one: `authenticated` with no provider
/// cannot enforce anything, so it serves openly rather than locking everyone
/// out of their own deployment. `router()` logs a warning about exactly this;
/// the behaviour is pinned here so it can never become accidental.
#[tokio::test]
async fn authenticated_without_a_provider_cannot_enforce_and_says_so() {
    let app = build(AuthMode::Authenticated, None);
    let (status, _) = call(&app, anonymous_get("/api/v1/status")).await;
    assert_eq!(status, StatusCode::OK);

    let (_, body) = call(&app, anonymous_get("/api/v1/auth/mode")).await;
    let mode: Value = serde_json::from_str(&body).expect("mode is json");
    assert_eq!(
        mode["mode"], "local_trusted",
        "the dashboard must be told what is actually in force, not what was configured"
    );
}

// ─── Gated deployment: authentication ────────────────────────────────────

#[tokio::test]
async fn an_anonymous_request_is_rejected() {
    let app = guarded(Role::Board);
    let response = send(&app, anonymous_get("/api/v1/status")).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok()),
        Some("Bearer realm=\"ever-async\""),
        "a 401 must carry a challenge the client can act on"
    );
    assert_eq!(read_body(response).await, r#"{"error":"unauthorized"}"#);
}

#[tokio::test]
async fn a_token_the_provider_accepts_gets_through() {
    let app = guarded(Role::Board);
    let (status, body) = call(&app, get_as("/api/v1/status", GOOD_TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<Value>(&body).expect("status is json"),
        json!({ "plugins": [{
            "id": "stub", "name": "Stub Auth", "version": "0.0.0", "kind": "auth"
        }] })
    );

    let (status, body) = call(&app, get_as("/api/v1/auth/me", GOOD_TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<Value>(&body).expect("me is json")["user_id"],
        USER_ID
    );
}

/// The cookie path, for a dashboard that would rather not keep a token in JS.
#[tokio::test]
async fn a_session_cookie_authenticates_too() {
    let app = guarded(Role::Board);
    let request = Request::get("/api/v1/status")
        .header(
            header::COOKIE,
            format!("theme=dark; everasync_session={GOOD_TOKEN}"),
        )
        .body(Body::empty())
        .expect("build request");
    let (status, _) = call(&app, request).await;
    assert_eq!(status, StatusCode::OK);
}

/// Webhooks and probes are the two things that provably cannot present a
/// credential of ours, and they are the only two prefixes on the allowlist.
#[tokio::test]
async fn probes_and_webhooks_stay_public() {
    let app = guarded(Role::Board);

    let (status, body) = call(&app, anonymous_get("/healthz")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "ok");

    // No channel plugin is registered, so the pipeline answers "unknown
    // channel" — a 404. That it is 404 and not 401 is the assertion: the
    // request reached the pipeline instead of dying at the gate.
    let request = Request::post("/ingress/slack/events")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .expect("build request");
    let (status, _) = call(&app, request).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a Slack webhook must reach the channel plugin, which verifies its HMAC"
    );
}

/// A scrape names every configured channel and counts every conversation.
/// That is operational detail, so `/metrics` is not on the allowlist. (This
/// pipeline has processed nothing, so the exposition is legitimately empty —
/// the content is covered by the unit test in `lib.rs`.)
#[tokio::test]
async fn metrics_is_not_public() {
    let app = guarded(Role::Viewer);
    let (status, _) = call(&app, anonymous_get("/metrics")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _) = call(&app, get_as("/metrics", GOOD_TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
}

/// The gate must not turn an unknown path into a 401 — that would let an
/// anonymous caller map which routes exist by watching 401 and 404 diverge.
/// Unknown paths belong to the dashboard fallback, which is deliberately
/// outside the gate: a login form has to load before anyone can log in.
#[tokio::test]
async fn an_unknown_path_is_left_to_the_dashboard() {
    let app = guarded(Role::Board);
    let (status, _) = call(&app, anonymous_get("/api/v1/does-not-exist")).await;
    assert_ne!(status, StatusCode::UNAUTHORIZED);
    assert_ne!(status, StatusCode::FORBIDDEN);
}

// ─── Gated deployment: authorization ─────────────────────────────────────

#[tokio::test]
async fn a_viewer_may_read_but_not_write() {
    let app = guarded(Role::Viewer);

    let (status, _) = call(&app, get_as("/api/v1/charter", GOOD_TOKEN)).await;
    assert_eq!(status, StatusCode::OK);

    let charter = json!({ "rules": ["Link the ticket you are talking about."] });
    let (status, body) = call(
        &app,
        json_request("PUT", "/api/v1/charter", Some(GOOD_TOKEN), charter),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body, r#"{"error":"forbidden"}"#);

    let (status, _) = call(
        &app,
        json_request(
            "PUT",
            "/api/v1/policies/slack/C1",
            Some(GOOD_TOKEN),
            serde_json::to_value(ChannelPolicy::default()).expect("policy serializes"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = call(
        &app,
        json_request("POST", "/api/v1/digest/send", Some(GOOD_TOKEN), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn an_operator_may_tune_but_not_deliver() {
    let app = guarded(Role::Operator);

    let charter = json!({ "rules": ["Say what you need and by when."] });
    let (status, _) = call(
        &app,
        json_request("PUT", "/api/v1/charter", Some(GOOD_TOKEN), charter),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, _) = call(
        &app,
        json_request(
            "PUT",
            "/api/v1/policies/slack/C1",
            Some(GOOD_TOKEN),
            serde_json::to_value(ChannelPolicy::default()).expect("policy serializes"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // Sending reaches real people and cannot be recalled: board only.
    let (status, _) = call(
        &app,
        json_request("POST", "/api/v1/digest/send", Some(GOOD_TOKEN), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_board_may_deliver() {
    let app = guarded(Role::Board);
    let (status, _) = call(
        &app,
        json_request("POST", "/api/v1/digest/send", Some(GOOD_TOKEN), json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
}

// ─── Login ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn login_issues_a_session_that_then_authenticates() {
    let app = guarded(Role::Operator);

    let (status, body) = call(
        &app,
        json_request(
            "POST",
            "/api/v1/auth/login",
            // Anonymous on purpose: a caller cannot present a session before
            // it has one.
            None,
            json!({ "user": LOGIN_USER, "password": LOGIN_PASSWORD }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let session: Value = serde_json::from_str(&body).expect("session is json");
    assert_eq!(session["principal"]["user_id"], USER_ID);
    let token = session["token"].as_str().expect("session carries a token");

    let (status, body) = call(&app, get_as("/api/v1/auth/me", token)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<Value>(&body).expect("me is json")["user_id"],
        USER_ID
    );
}

#[tokio::test]
async fn a_wrong_password_is_the_same_401_as_everything_else() {
    let app = guarded(Role::Operator);
    let (status, body) = call(
        &app,
        json_request(
            "POST",
            "/api/v1/auth/login",
            None,
            json!({ "user": LOGIN_USER, "password": "wrong" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, r#"{"error":"unauthorized"}"#);

    // Same for a user that does not exist — the two are indistinguishable,
    // which is what stops an attacker enumerating accounts.
    let (status, other) = call(
        &app,
        json_request(
            "POST",
            "/api/v1/auth/login",
            None,
            json!({ "user": "nobody-here", "password": "wrong" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(other, body);
}

/// A provider that only verifies externally-issued credentials serves no login
/// route at all — there is nothing there to probe or brute-force.
#[tokio::test]
async fn no_login_route_when_the_provider_issues_no_sessions() {
    let app = build(
        AuthMode::Authenticated,
        Some(StubAuth::arc(Role::Board, false)),
    );

    // The path is unrouted, so it lands on the dashboard fallback rather than
    // on a handler. What matters is that credentials never reach the provider
    // and no session comes back, whatever that fallback happens to answer.
    let (_, body) = call(
        &app,
        json_request(
            "POST",
            "/api/v1/auth/login",
            None,
            json!({ "user": LOGIN_USER, "password": LOGIN_PASSWORD }),
        ),
    )
    .await;
    assert!(
        serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| v.get("token").cloned())
            .is_none(),
        "a provider that issues no sessions must have no login route, got: {body}"
    );

    let (_, body) = call(&app, anonymous_get("/api/v1/auth/mode")).await;
    assert_eq!(
        serde_json::from_str::<Value>(&body).expect("mode is json"),
        json!({
            "mode": "authenticated",
            "supports_login": false,
            "provider": "stub",
            "sso_providers": [],
            "connections_enabled": false,
            "supports_tenant_creation": false,
        }),
        "the dashboard must ask for a token, not render a login form"
    );
}

// ─── The rule everything else exists to protect ──────────────────────────

/// The stub rejects with a message naming the failure mode ("expired"), the
/// account, and the presented token. None of it may reach the client — the
/// response is byte-identical to the one an empty request gets.
#[tokio::test]
async fn a_rejection_never_says_why() {
    let app = guarded(Role::Board);

    let (status, body) = call(&app, get_as("/api/v1/status", BAD_TOKEN)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let lowered = body.to_lowercase();
    for leak in [
        "expired",
        "session",
        "presented",
        USER_ID,
        BAD_TOKEN,
        "2026",
    ] {
        assert!(
            !lowered.contains(&leak.to_lowercase()),
            "the 401 body leaked `{leak}`: {body}"
        );
    }
    assert_eq!(body, r#"{"error":"unauthorized"}"#);

    // Byte-identical to the no-credential answer: presenting a wrong token
    // teaches a caller nothing that presenting none would not.
    let (_, anonymous) = call(&app, anonymous_get("/api/v1/status")).await;
    assert_eq!(body, anonymous);
}
