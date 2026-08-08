//! The **whole** SSO flow, executed: start → callback → code exchange →
//! profile fetch → tenant resolution → session mint → authenticated request →
//! tenant switch.
//!
//! `tests/oauth.rs` proves the half of the flow a server can do alone: the
//! `/start` redirect, the shape of a refusal, the routes that must not exist.
//! It stops at the callback, because finishing one needs an identity provider
//! to answer with — and that is exactly the half the owner's first real login
//! runs through. Everything downstream of `exchange` (a token endpoint that
//! answers, a profile that maps, a tenant that gets provisioned, a session that
//! authenticates the next request) had never been executed end to end.
//!
//! So this file stands one up. [`start_idp`] is a real axum server on
//! `127.0.0.1:0` — an ephemeral port, never a fixed one — serving the exact
//! paths [`ProviderKind`]'s endpoint table names, and the provider under test
//! is pointed at it with [`OAuthConfig::with_endpoint_origin`]. Nothing is
//! mocked below that: the code travels over a real socket, the client secret is
//! presented in a real form body, the access token comes back over the wire and
//! is presented as a real bearer, and the tenant is resolved out of real
//! storage by the real `sign_in_principal`.
//!
//! Two properties are asserted everywhere rather than in one test:
//!
//! - **A session token only ever arrives in a URL fragment**, and a refusal
//!   never produces one at all — checked by counting the provider's live
//!   sessions across the attempt, not merely by reading the redirect.
//! - **The tenant comes from storage.** Test [`user_b_reads_their_own_charter_not_user_as`]
//!   proves it through the HTTP surface, which is where it matters: two people
//!   who signed in through the same route, holding two tokens, cannot see each
//!   other's rows.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Form, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

use ever_async_auth_oauth::{OAuthConfig, OAuthProvider, ProviderKind, TOKEN_PREFIX};
use ever_async_core::{
    chrono::Utc, AuthConfig, AuthMode, ChannelPolicy, Charter, DigestConfig, Membership,
    MemoryStorage, Pipeline, PluginRegistry, Role, Storage, Tenant, WorkspaceBinding,
};

/// The public origin this deployment is served at. Every callback URL is built
/// from it, and never from anything a request said.
const BASE_URL: &str = "https://async.ever.co";

/// Fake client credentials, in the shape each provider issues. They are
/// asserted on — the token exchange has to present the right ones — so they are
/// named rather than inlined.
const SLACK_CLIENT_ID: &str = "1234.5678";
const SLACK_CLIENT_SECRET: &str = "slack-client-secret-fixture";
const GOOGLE_CLIENT_ID: &str = "fixture.apps.googleusercontent.com";
const GOOGLE_CLIENT_SECRET: &str = "google-client-secret-fixture";

/// The Slack team both Acme people sign in from.
const ACME_TEAM: &str = "T0ACME0001";

// ─── The stub identity provider ──────────────────────────────────────────

/// What the stub knows. Guarded by a plain `Mutex` because a test asserts on it
/// from outside the request path.
#[derive(Default)]
struct IdpInner {
    /// Authorization code → the profile document `userinfo` will answer with.
    /// A code the test never registered is one the stub refuses, exactly as a
    /// real provider refuses an invented one.
    codes: HashMap<String, Value>,
    /// Access token → profile. Populated only by a successful exchange, so a
    /// profile call made with anything but a token this stub issued fails —
    /// which is what proves the exchange really happened.
    tokens: HashMap<String, Value>,
    /// Every form the token endpoint received, oldest first.
    token_calls: Vec<HashMap<String, String>>,
}

/// A running stub identity provider.
struct Idp {
    /// `http://127.0.0.1:<ephemeral>` — what the provider under test is aimed at.
    origin: String,
    inner: Arc<Mutex<IdpInner>>,
}

impl Idp {
    /// Make `code` redeemable, for the person `profile` describes.
    fn register(&self, code: &str, profile: Value) {
        self.lock().codes.insert(code.to_string(), profile);
    }

    /// Every form the token endpoint has received.
    fn token_calls(&self) -> Vec<HashMap<String, String>> {
        self.lock().token_calls.clone()
    }

    /// How many times a code was presented to the token endpoint. Zero after a
    /// refusal that was decided before any network call — which is the point of
    /// deciding it there.
    fn exchanges_of(&self, code: &str) -> usize {
        self.lock()
            .token_calls
            .iter()
            .filter(|form| form.get("code").map(String::as_str) == Some(code))
            .count()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, IdpInner> {
        self.inner.lock().expect("stub idp mutex")
    }
}

/// `POST` the token endpoint: redeem a code for an access token.
///
/// Answers failure the way Slack does — HTTP **200** with `ok: false` — because
/// that is the case the crate's `extract_access_token` exists for, and a stub
/// that answered 4xx instead would never exercise it.
async fn stub_token(
    State(state): State<Arc<Mutex<IdpInner>>>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let mut inner = state.lock().expect("stub idp mutex");
    inner.token_calls.push(form.clone());

    let Some(profile) = form
        .get("code")
        .and_then(|code| inner.codes.get(code))
        .cloned()
    else {
        return Json(json!({ "ok": false, "error": "invalid_code" })).into_response();
    };
    let code = form.get("code").cloned().unwrap_or_default();

    // Deliberately not the code itself: a profile call that "works" with the
    // code would hide an exchange that never ran.
    let access_token = format!("stub-access-token-for-{code}");
    inner.tokens.insert(access_token.clone(), profile);
    Json(json!({
        "ok": true,
        "access_token": access_token,
        "token_type": "bearer",
    }))
    .into_response()
}

/// `GET` the userinfo endpoint: the profile behind a bearer token.
async fn stub_userinfo(State(state): State<Arc<Mutex<IdpInner>>>, headers: HeaderMap) -> Response {
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or_default()
        .to_string();

    match state
        .lock()
        .expect("stub idp mutex")
        .tokens
        .get(&presented)
        .cloned()
    {
        Some(profile) => Json(profile).into_response(),
        None => (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "ok": false, "error": "invalid_auth" })),
        )
            .into_response(),
    }
}

/// Stand up the stub on an ephemeral port and wait — by polling, never by
/// sleeping a guessed interval — until it actually answers HTTP.
///
/// Port `0` on purpose: this machine has reserved port ranges, and a hard-coded
/// port is a test that fails for a reason that has nothing to do with the code.
async fn start_idp() -> Idp {
    let inner = Arc::new(Mutex::new(IdpInner::default()));
    let app = Router::new()
        // Slack, over OpenID Connect. Paths are exactly what rebasing
        // `https://slack.com/api/openid.connect.*` onto this origin produces.
        .route("/api/openid.connect.token", post(stub_token))
        .route("/api/openid.connect.userInfo", get(stub_userinfo))
        // Google: `https://oauth2.googleapis.com/token` and
        // `https://openidconnect.googleapis.com/v1/userinfo`.
        .route("/token", post(stub_token))
        .route("/v1/userinfo", get(stub_userinfo))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(Arc::clone(&inner));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral port on the loopback");
    let addr = listener.local_addr().expect("the bound address");
    tokio::spawn(async move {
        // The test process ends when the tests do; a serve error here would
        // surface as the stub not answering, which the poll below reports.
        let _ = axum::serve(listener, app).await;
    });

    let deadline = Instant::now() + Duration::from_secs(10);
    while !idp_answers(addr).await {
        assert!(
            Instant::now() < deadline,
            "the stub identity provider never answered on {addr}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    Idp {
        origin: format!("http://{addr}"),
        inner,
    }
}

/// One readiness probe: a real HTTP request, so "the port is open" is not
/// mistaken for "the router is serving".
async fn idp_answers(addr: SocketAddr) -> bool {
    let Ok(mut stream) = tokio::net::TcpStream::connect(addr).await else {
        return false;
    };
    let probe = format!("GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    if stream.write_all(probe.as_bytes()).await.is_err() {
        return false;
    }
    let mut answer = String::new();
    if stream.read_to_string(&mut answer).await.is_err() {
        return false;
    }
    answer.starts_with("HTTP/1.1 200")
}

// ─── Profile fixtures ────────────────────────────────────────────────────

/// A Slack `openid.connect.userInfo` document. `team` is the claim that binds a
/// login to a workspace, and therefore to a tenant.
fn slack_profile(subject: &str, email: &str, team: Option<&str>) -> Value {
    let mut profile = json!({
        "ok": true,
        "sub": subject,
        "https://slack.com/user_id": subject,
        "email": email,
        "email_verified": true,
        "name": subject,
    });
    if let Some(team) = team {
        profile["https://slack.com/team_id"] = json!(team);
        profile["https://slack.com/team_name"] = json!("Acme Corp");
    }
    profile
}

/// The same person, with the address the provider has **not** confirmed.
fn unverified_slack_profile(subject: &str, email: &str) -> Value {
    let mut profile = slack_profile(subject, email, None);
    profile["email_verified"] = json!(false);
    profile
}

fn google_profile(subject: &str, email: &str) -> Value {
    json!({
        "sub": subject,
        "email": email,
        "email_verified": true,
        "name": subject,
    })
}

// ─── The server under test ───────────────────────────────────────────────

/// A whole deployment: the router, the provider that mints its sessions, and
/// the storage every tenant decision is read out of.
struct Server {
    app: Router,
    oauth: Arc<OAuthProvider>,
    storage: Arc<dyn Storage>,
}

/// Slack and Google, both aimed at the stub, with an optional domain allowlist.
///
/// Slack sends no PKCE (its OpenID Connect does not take one) and Google does,
/// so between them the two branches of the authorize/exchange code are both
/// live.
fn oauth_provider(idp: &Idp, allowed_domains: &[&str]) -> Arc<OAuthProvider> {
    let mut config = OAuthConfig::new(BASE_URL)
        .with_provider(ProviderKind::Slack, SLACK_CLIENT_ID, SLACK_CLIENT_SECRET)
        .with_provider(ProviderKind::Google, GOOGLE_CLIENT_ID, GOOGLE_CLIENT_SECRET)
        .with_endpoint_origin(ProviderKind::Slack, idp.origin.clone())
        .with_endpoint_origin(ProviderKind::Google, idp.origin.clone());
    if !allowed_domains.is_empty() {
        config = config.with_allowed_domains(allowed_domains.iter().copied());
    }
    Arc::new(OAuthProvider::new(config).expect("the oauth provider should build"))
}

/// Wire it the way a real deployment does: the *same* provider in the registry
/// (so the sessions it mints authenticate later requests) and as the router's
/// SSO provider (so there is something to mint them with).
fn build_server(idp: &Idp, allowed_domains: &[&str]) -> Server {
    let oauth = oauth_provider(idp, allowed_domains);
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let registry = PluginRegistry::new();
    // Coerced to `Arc<dyn AuthProvider>` at the call site: the same object
    // verifies the sessions the router half mints.
    registry.set_auth(oauth.clone());

    let pipeline = Pipeline::new(
        Arc::new(registry),
        Arc::clone(&storage),
        ChannelPolicy::default(),
        Charter::default(),
    );
    let app = ever_async_server::router_with_sso(
        pipeline,
        DigestConfig::default(),
        AuthConfig {
            mode: AuthMode::Authenticated,
            ..AuthConfig::default()
        },
        Some(Arc::clone(&oauth)),
    );

    Server {
        app,
        oauth,
        storage,
    }
}

/// A stub plus a server pointed at it — the first two lines of every test.
async fn deployment(allowed_domains: &[&str]) -> (Idp, Server) {
    let idp = start_idp().await;
    let server = build_server(&idp, allowed_domains);
    (idp, server)
}

// ─── Driving the flow ────────────────────────────────────────────────────

async fn send(app: &Router, request: Request<Body>) -> Response {
    app.clone().oneshot(request).await.expect("router oneshot")
}

async fn get_path(app: &Router, path: &str) -> Response {
    send(
        app,
        Request::get(path).body(Body::empty()).expect("request"),
    )
    .await
}

async fn get_with_token(app: &Router, path: &str, token: &str) -> Response {
    send(
        app,
        Request::get(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await
}

async fn send_json(
    app: &Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Value,
) -> Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json");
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
    let bytes = axum::body::to_bytes(response.into_body(), 256 * 1024)
        .await
        .expect("read body");
    String::from_utf8(bytes.to_vec()).expect("body is utf-8")
}

async fn read_json(response: Response) -> Value {
    serde_json::from_str(&read_body(response).await).expect("body is json")
}

fn location(response: &Response) -> String {
    response
        .headers()
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

fn param(url: &str, key: &str) -> Option<String> {
    let (_, query) = url.split_once('?')?;
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, value)| {
            urlencoding::decode(value)
                .expect("valid percent-encoding")
                .into_owned()
        })
}

/// What the dashboard was handed: a session token, or a bare error code.
#[derive(Debug, PartialEq, Eq)]
enum Handoff {
    Token(String),
    Error(String),
}

/// Read the handoff out of a finished sign-in, asserting the shape both
/// outcomes must share: a redirect to the dashboard root carrying everything in
/// the **fragment**, never in a query string a server would log.
fn handoff(response: &Response) -> Handoff {
    let url = location(response);
    assert!(
        url.starts_with("/#"),
        "the dashboard reads a fragment: {url}"
    );
    assert!(
        !url.contains('?'),
        "a handoff must never ride a query string: {url}"
    );

    let fragment = &url[2..];
    if let Some(encoded) = fragment.strip_prefix("token=") {
        let token = urlencoding::decode(encoded)
            .expect("valid percent-encoding")
            .into_owned();
        assert!(
            token.starts_with(TOKEN_PREFIX),
            "not a session token this server minted"
        );
        return Handoff::Token(token);
    }
    match fragment.strip_prefix("error=") {
        Some(code) => Handoff::Error(code.to_string()),
        None => panic!("neither a token nor an error code: {url}"),
    }
}

/// `GET /start`, returning the `state` the identity provider would carry back.
async fn start_login(app: &Router, provider: &str) -> String {
    let response = get_path(app, &format!("/api/v1/auth/oauth/{provider}/start")).await;
    assert_eq!(
        response.status(),
        StatusCode::FOUND,
        "starting a login must redirect the browser to {provider}"
    );
    let url = location(&response);
    param(&url, "state").unwrap_or_else(|| panic!("an authorize URL must carry a state: {url}"))
}

/// `GET /callback?code&state`, asserting only what every outcome shares.
async fn finish_login(app: &Router, provider: &str, code: &str, state: &str) -> Response {
    let response = get_path(
        app,
        &format!(
            "/api/v1/auth/oauth/{provider}/callback?code={}&state={}",
            urlencoding::encode(code),
            urlencoding::encode(state)
        ),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::FOUND,
        "a browser mid-sign-in must be sent somewhere it can render"
    );
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store"),
        "a sign-in redirect carries a session token and is never cached"
    );
    response
}

/// A complete sign-in: register the identity, click the button, come back with
/// the code. Returns whatever the dashboard was handed.
async fn sign_in(
    server: &Server,
    idp: &Idp,
    provider: &str,
    code: &str,
    profile: Value,
) -> Handoff {
    idp.register(code, profile);
    let state = start_login(&server.app, provider).await;
    let response = finish_login(&server.app, provider, code, &state).await;
    handoff(&response)
}

/// A sign-in that must succeed, yielding the session token.
async fn sign_in_ok(
    server: &Server,
    idp: &Idp,
    provider: &str,
    code: &str,
    profile: Value,
) -> String {
    match sign_in(server, idp, provider, code, profile).await {
        Handoff::Token(token) => token,
        Handoff::Error(code) => panic!("sign-in should have succeeded, got #error={code}"),
    }
}

/// A sign-in that must be refused, yielding the bare error code — and proving
/// no session was minted, which is the assertion that actually matters.
async fn sign_in_refused(
    server: &Server,
    idp: &Idp,
    provider: &str,
    code: &str,
    profile: Value,
) -> String {
    let before = server.oauth.session_count();
    let outcome = sign_in(server, idp, provider, code, profile).await;
    assert_eq!(
        server.oauth.session_count(),
        before,
        "a refused sign-in minted a session"
    );
    match outcome {
        Handoff::Error(code) => code,
        Handoff::Token(_) => panic!("sign-in should have been refused but handed back a token"),
    }
}

/// `GET /api/v1/auth/me` — the principal a token resolves to.
async fn me(app: &Router, token: &str) -> Value {
    let response = get_with_token(app, "/api/v1/auth/me", token).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "a freshly minted session must authenticate the next request"
    );
    read_json(response).await
}

async fn put_charter(app: &Router, token: &str, rule: &str) -> Response {
    send_json(
        app,
        "PUT",
        "/api/v1/charter",
        Some(token),
        json!({ "rules": [rule] }),
    )
    .await
}

async fn get_charter(app: &Router, token: &str) -> Vec<String> {
    let response = get_with_token(app, "/api/v1/charter", token).await;
    assert_eq!(response.status(), StatusCode::OK);
    read_json(response).await["rules"]
        .as_array()
        .expect("rules is an array")
        .iter()
        .map(|rule| rule.as_str().unwrap_or_default().to_string())
        .collect()
}

async fn switch_tenant(app: &Router, token: &str, tenant: &str) -> Response {
    send_json(
        app,
        "POST",
        "/api/v1/auth/switch-tenant",
        Some(token),
        json!({ "tenant": tenant }),
    )
    .await
}

// ─── 1 ── Happy path: a brand-new person ─────────────────────────────────

/// **The test the owner's first login is.** Click "Continue with Slack", come
/// back with a code, and end up holding a working session in a tenant that did
/// not exist a moment ago.
///
/// Every hop is asserted, because every hop is somewhere it can break: the
/// exchange has to present *this* deployment's client credentials and callback,
/// the profile has to be fetched with the token the exchange returned, the
/// tenant has to be provisioned from the email domain, and the token has to be
/// a credential the very next request accepts.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_person_signs_in_and_lands_in_a_freshly_provisioned_tenant() {
    let (idp, server) = deployment(&[]).await;

    // Nothing exists yet — the assertion the word "provisioned" rests on.
    assert!(server
        .storage
        .get_tenant_by_slug("acme-example")
        .await
        .expect("lookup")
        .is_none());
    assert_eq!(server.oauth.session_count(), 0);

    let token = sign_in_ok(
        &server,
        &idp,
        "slack",
        "code-alice-first",
        slack_profile("U-ALICE", "alice@acme.example", Some(ACME_TEAM)),
    )
    .await;

    // ── The exchange really happened, against the real endpoint, with the
    //    credentials and the callback this deployment was configured with.
    let calls = idp.token_calls();
    assert_eq!(calls.len(), 1, "the code was redeemed exactly once");
    let form = &calls[0];
    assert_eq!(
        form.get("grant_type").map(String::as_str),
        Some("authorization_code")
    );
    assert_eq!(
        form.get("code").map(String::as_str),
        Some("code-alice-first")
    );
    assert_eq!(
        form.get("client_id").map(String::as_str),
        Some(SLACK_CLIENT_ID)
    );
    assert!(
        form.get("client_secret").map(String::as_str) == Some(SLACK_CLIENT_SECRET),
        "the token exchange must present this deployment's client secret"
    );
    assert_eq!(
        form.get("redirect_uri").map(String::as_str),
        Some(format!("{BASE_URL}/api/v1/auth/oauth/slack/callback").as_str()),
        "the callback is built from the configured base_url, never from the request"
    );
    // Slack's OpenID Connect takes no PKCE, so none was sent.
    assert!(!form.contains_key("code_verifier"));

    // ── The session works, and says who and where.
    let principal = me(&server.app, &token).await;
    assert_eq!(principal["user_id"], "slack:U-ALICE");
    assert_eq!(
        principal["tenant"], "acme-example",
        "a new signup's tenant comes from their email domain"
    );
    assert_eq!(
        principal["roles"],
        json!(["board"]),
        "their own tenant, so: the board of it"
    );
    assert_eq!(
        principal["memberships"],
        json!([{ "tenant": "acme-example", "tenant_name": "acme.example", "roles": ["board"] }])
    );

    // ── And the tenant is real, new, and empty.
    let tenant = server
        .storage
        .get_tenant("acme-example")
        .await
        .expect("lookup")
        .expect("the sign-in provisioned a tenant");
    assert_eq!(tenant.slug, "acme-example");
    assert_eq!(tenant.display_name, "acme.example");
    assert!(server
        .storage
        .get_charter("acme-example")
        .await
        .expect("charter")
        .is_none());
    assert_eq!(server.oauth.session_count(), 1);
}

/// The same thing through Google, whose flow additionally carries PKCE — so the
/// verifier held against the state is proved to travel back to the token
/// endpoint, which no test could show before this one.
#[tokio::test(flavor = "multi_thread")]
async fn a_google_sign_in_completes_the_pkce_round_trip() {
    let (idp, server) = deployment(&[]).await;

    let token = sign_in_ok(
        &server,
        &idp,
        "google",
        "code-carol",
        google_profile("110248495921238986420", "carol@initech.example"),
    )
    .await;

    let calls = idp.token_calls();
    assert_eq!(calls.len(), 1);
    let verifier = calls[0]
        .get("code_verifier")
        .expect("google's exchange must carry the PKCE verifier");
    assert!(
        verifier.len() >= 43,
        "a PKCE verifier is at least 43 characters"
    );
    assert_eq!(
        calls[0].get("client_id").map(String::as_str),
        Some(GOOGLE_CLIENT_ID)
    );

    let principal = me(&server.app, &token).await;
    assert_eq!(principal["user_id"], "google:110248495921238986420");
    assert_eq!(principal["tenant"], "initech-example");
}

// ─── 2 ── A second person from the same workspace ────────────────────────

/// **The no-picker path.** Once a Slack team is bound to a tenant, everyone who
/// signs in from that team lands in it — they are not each handed a private
/// tenant they would then have to be invited out of.
///
/// Bob's own email domain would have provisioned `acme-example-2`, so asserting
/// that no such tenant exists is what proves the binding decided this, and not
/// a coincidence of slugs.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_person_from_a_bound_workspace_joins_the_same_tenant() {
    let (idp, server) = deployment(&[]).await;

    // Alice signs up first and gets her own tenant.
    let alice = sign_in_ok(
        &server,
        &idp,
        "slack",
        "code-alice",
        slack_profile("U-ALICE", "alice@acme.example", Some(ACME_TEAM)),
    )
    .await;
    assert_eq!(me(&server.app, &alice).await["tenant"], "acme-example");

    // Then someone installs the app into Acme's Slack, which is what writes the
    // binding. (Ever Async's install flow does this; nothing in the login path
    // may, because a login must never be able to claim a tenant.)
    server
        .storage
        .bind_workspace(&WorkspaceBinding {
            channel: "slack".to_string(),
            workspace: ACME_TEAM.to_string(),
            tenant: "acme-example".to_string(),
            label: "Acme Corp".to_string(),
            installed_at: Utc::now(),
        })
        .await
        .expect("bind the workspace");

    // Bob signs in from the same team.
    let bob = sign_in_ok(
        &server,
        &idp,
        "slack",
        "code-bob",
        slack_profile("U-BOB", "bob@acme.example", Some(ACME_TEAM)),
    )
    .await;

    let principal = me(&server.app, &bob).await;
    assert_eq!(principal["user_id"], "slack:U-BOB");
    assert_eq!(
        principal["tenant"], "acme-example",
        "a login from a bound workspace lands in that workspace's tenant"
    );
    assert_eq!(
        principal["roles"],
        json!(["viewer"]),
        "joining a workspace is not being trusted to retune it"
    );
    assert_eq!(
        principal["memberships"],
        json!([{ "tenant": "acme-example", "tenant_name": "Acme Corp", "roles": ["viewer"] }]),
        "the join is recorded, so the switcher has it and an operator can promote it"
    );

    // No second tenant was invented along the way — not the one Bob's domain
    // would have produced, and not any other.
    assert!(server
        .storage
        .get_tenant_by_slug("acme-example-2")
        .await
        .expect("lookup")
        .is_none());
    assert_eq!(
        server
            .storage
            .list_tenants_for_user("slack:U-BOB")
            .await
            .expect("memberships")
            .len(),
        1
    );
}

// ─── 3 ── The same person, twice ─────────────────────────────────────────

/// Signing in again is not signing up again: the second login finds the
/// membership the first one wrote, and provisions nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_returning_person_does_not_get_a_second_tenant() {
    let (idp, server) = deployment(&[]).await;

    let first = sign_in_ok(
        &server,
        &idp,
        "slack",
        "code-alice-1",
        slack_profile("U-ALICE", "alice@acme.example", Some(ACME_TEAM)),
    )
    .await;
    let second = sign_in_ok(
        &server,
        &idp,
        "slack",
        "code-alice-2",
        slack_profile("U-ALICE", "alice@acme.example", Some(ACME_TEAM)),
    )
    .await;

    assert_ne!(first, second, "each login mints its own session");
    for token in [&first, &second] {
        let principal = me(&server.app, token).await;
        assert_eq!(principal["user_id"], "slack:U-ALICE");
        assert_eq!(principal["tenant"], "acme-example");
        assert_eq!(principal["roles"], json!(["board"]));
        assert_eq!(
            principal["memberships"].as_array().map(Vec::len),
            Some(1),
            "a returning login must not accumulate memberships"
        );
    }

    assert!(
        server
            .storage
            .get_tenant_by_slug("acme-example-2")
            .await
            .expect("lookup")
            .is_none(),
        "the second sign-in provisioned a duplicate tenant"
    );
    assert_eq!(idp.token_calls().len(), 2, "two logins, two exchanges");
}

// ─── 4 ── Tenant isolation, through the real HTTP surface ────────────────

/// **The guarantee everything else rests on.** Two people sign in through the
/// same public route, land in different tenants, and each reads their own rows
/// — asserted through the API with two real session tokens, not by calling
/// storage directly, because the API is where a leak would actually happen.
#[tokio::test(flavor = "multi_thread")]
async fn user_b_reads_their_own_charter_not_user_as() {
    let (idp, server) = deployment(&[]).await;

    let alice = sign_in_ok(
        &server,
        &idp,
        "slack",
        "code-alice",
        slack_profile("U-ALICE", "alice@acme.example", Some(ACME_TEAM)),
    )
    .await;
    let bob = sign_in_ok(
        &server,
        &idp,
        "slack",
        "code-bob",
        // A different person, a different company, a different Slack.
        slack_profile("U-BOB", "bob@initech.example", Some("T0INITECH")),
    )
    .await;

    assert_eq!(me(&server.app, &alice).await["tenant"], "acme-example");
    assert_eq!(me(&server.app, &bob).await["tenant"], "initech-example");

    const ACME_RULE: &str = "Acme: every decision lands in a thread.";
    const INITECH_RULE: &str = "Initech: no meeting without an agenda.";

    // Alice writes her tenant's charter. Nothing in the request names a tenant
    // — it comes from her session.
    assert_eq!(
        put_charter(&server.app, &alice, ACME_RULE).await.status(),
        StatusCode::NO_CONTENT
    );

    // Bob, holding his own token, does not see it: he gets the deployment's
    // default charter, because his tenant has saved none.
    let bobs_view = get_charter(&server.app, &bob).await;
    assert!(
        !bobs_view.iter().any(|rule| rule == ACME_RULE),
        "user B read user A's charter: {bobs_view:?}"
    );
    assert_eq!(bobs_view, Charter::default().rules);

    // Bob writes his own, and the two stay apart in both directions.
    assert_eq!(
        put_charter(&server.app, &bob, INITECH_RULE).await.status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(get_charter(&server.app, &alice).await, vec![ACME_RULE]);
    assert_eq!(get_charter(&server.app, &bob).await, vec![INITECH_RULE]);

    // And a raw read of the response body carries no trace of the other tenant.
    let raw = read_body(get_with_token(&server.app, "/api/v1/charter", &bob).await).await;
    assert!(
        !raw.contains("Acme"),
        "user A's tenant leaked into B's read: {raw}"
    );
    assert!(!raw.contains("acme-example"), "{raw}");

    // Storage agrees, which is the point: the API is scoped, not filtered.
    assert_eq!(
        server
            .storage
            .get_charter("acme-example")
            .await
            .expect("charter")
            .map(|charter| charter.rules),
        Some(vec![ACME_RULE.to_string()])
    );
}

// ─── 5 ── Switching tenant ───────────────────────────────────────────────

/// Someone who belongs in two places can move between them, and the re-issued
/// session carries the roles held *there* — while a tenant they do not belong
/// to stays a 403 with nothing else changed.
#[tokio::test(flavor = "multi_thread")]
async fn a_principal_with_two_memberships_switches_and_only_to_their_own() {
    let (idp, server) = deployment(&[]).await;

    // Somebody else's real, populated tenant — the 403 target.
    let bob = sign_in_ok(
        &server,
        &idp,
        "slack",
        "code-bob",
        slack_profile("U-BOB", "bob@initech.example", None),
    )
    .await;
    assert_eq!(
        put_charter(&server.app, &bob, "Initech: internal only.")
            .await
            .status(),
        StatusCode::NO_CONTENT
    );

    // Alice signs up, then an operator adds her to a second tenant.
    sign_in_ok(
        &server,
        &idp,
        "slack",
        "code-alice-1",
        slack_profile("U-ALICE", "alice@acme.example", None),
    )
    .await;
    server
        .storage
        .create_tenant(&Tenant {
            id: "globex-example".to_string(),
            slug: "globex-example".to_string(),
            display_name: "globex.example".to_string(),
            created_at: Utc::now(),
        })
        .await
        .expect("create the second tenant");
    server
        .storage
        .upsert_membership(
            "slack:U-ALICE",
            &Membership::new("globex-example", vec![Role::Viewer]),
        )
        .await
        .expect("membership");

    // Her next login carries both.
    let alice = sign_in_ok(
        &server,
        &idp,
        "slack",
        "code-alice-2",
        slack_profile("U-ALICE", "alice@acme.example", None),
    )
    .await;
    let principal = me(&server.app, &alice).await;
    assert_eq!(principal["tenant"], "acme-example");
    assert_eq!(principal["roles"], json!(["board"]));
    assert_eq!(principal["memberships"].as_array().map(Vec::len), Some(2));

    // ── Switching to one she belongs to re-issues the session.
    let response = switch_tenant(&server.app, &alice, "globex-example").await;
    assert_eq!(response.status(), StatusCode::OK);
    let issued = read_json(response).await;
    let switched = issued["token"].as_str().expect("a new token").to_string();

    assert_ne!(switched, alice, "switching must re-issue the session");
    assert!(switched.starts_with(TOKEN_PREFIX));
    assert_eq!(issued["principal"]["tenant"], "globex-example");
    assert_eq!(
        issued["principal"]["roles"],
        json!(["viewer"]),
        "the roles are the ones held in the tenant switched *to*"
    );
    assert_eq!(
        issued["principal"]["memberships"].as_array().map(Vec::len),
        Some(2),
        "the switcher still needs somewhere to switch back to"
    );

    // The new token is a working credential bound to the new tenant, and the
    // old one keeps working, still bound to the old one.
    assert_eq!(me(&server.app, &switched).await["tenant"], "globex-example");
    assert_eq!(me(&server.app, &alice).await["tenant"], "acme-example");

    // ── Switching to a tenant she does not belong to buys nothing.
    for tenant in ["initech-example", "default", "", "acme-example "] {
        let response = switch_tenant(&server.app, &alice, tenant).await;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "switching to `{tenant}` must be refused"
        );
        let body = read_body(response).await;
        assert_eq!(body, r#"{"error":"forbidden"}"#);
        assert!(
            !body.contains("token") && !body.contains("Initech"),
            "a refusal leaked the other tenant: {body}"
        );
    }

    // Nothing about her own session moved, and Bob's charter is untouched.
    assert_eq!(me(&server.app, &alice).await["tenant"], "acme-example");
    assert_eq!(
        get_charter(&server.app, &bob).await,
        vec!["Initech: internal only."]
    );
}

// ─── 6 ── Rejections: each one costs a session ───────────────────────────

/// A `state` is single-use, so the second presentation of a completed login is
/// refused — and refused **before** any network call, which the stub's own
/// exchange count is the only way to prove.
#[tokio::test(flavor = "multi_thread")]
async fn a_replayed_state_is_refused_and_reaches_no_upstream() {
    let (idp, server) = deployment(&[]).await;

    idp.register(
        "code-alice",
        slack_profile("U-ALICE", "alice@acme.example", None),
    );
    let state = start_login(&server.app, "slack").await;

    let first = handoff(&finish_login(&server.app, "slack", "code-alice", &state).await);
    assert!(matches!(first, Handoff::Token(_)), "{first:?}");
    assert_eq!(server.oauth.session_count(), 1);
    assert_eq!(idp.exchanges_of("code-alice"), 1);

    // The identical callback, replayed.
    let replay = finish_login(&server.app, "slack", "code-alice", &state).await;
    assert_eq!(location(&replay), "/#error=unauthorized");
    assert_eq!(
        handoff(&replay),
        Handoff::Error("unauthorized".to_string()),
        "a replay must not hand back a token"
    );
    assert_eq!(
        server.oauth.session_count(),
        1,
        "the replay minted a second session"
    );
    assert_eq!(
        idp.exchanges_of("code-alice"),
        1,
        "the replay was allowed to reach the identity provider"
    );
}

/// A `state` this server never issued — an expired one swept from the map, a
/// forged one, a stale bookmark — is the same generic refusal, and it too costs
/// no upstream call. (Expiry itself is proved by the crate's own
/// `a_state_expires`: the TTL is not reachable from outside without waiting ten
/// minutes.)
#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_state_is_refused_generically() {
    let (idp, server) = deployment(&[]).await;
    idp.register(
        "code-alice",
        slack_profile("U-ALICE", "alice@acme.example", None),
    );

    for state in [
        "0".repeat(64),            // well-formed, never issued
        "not-a-state".to_string(), // not even the right shape
        String::new(),             // nothing at all
        "*".repeat(64),            // hostile shape
    ] {
        let response = finish_login(&server.app, "slack", "code-alice", &state).await;
        let url = location(&response);
        assert_eq!(url, "/#error=unauthorized", "state `{state}`");
        assert!(!url.contains("token="), "{url}");
        // The refusal names no check, no user and no input.
        for leak in ["expired", "replay", "unknown", "alice", "code-alice"] {
            assert!(!url.contains(leak), "the refusal leaked `{leak}`: {url}");
        }
    }

    assert_eq!(server.oauth.session_count(), 0, "a session was minted");
    assert_eq!(
        idp.exchanges_of("code-alice"),
        0,
        "an invented state reached the identity provider"
    );
}

/// A code the identity provider **refuses**, presented with a state this server
/// really issued — so unlike every other refusal here, the exchange runs.
///
/// Slack answers that with HTTP **200** and `{"ok": false}`, and the stub
/// deliberately copies it. No RFC 6749 parser can read a 200 as a failure, so
/// this is the case the crate's own `extract_access_token` exists for — and
/// until now nothing executed it over a socket: every other rejection in this
/// file is decided before any network call, and every sign-in that reaches the
/// token endpoint hands it a code the stub will redeem.
#[tokio::test(flavor = "multi_thread")]
async fn a_code_the_provider_refuses_is_the_same_generic_refusal() {
    let (idp, server) = deployment(&[]).await;

    // Nothing is registered for this code, so the stub refuses it the way Slack
    // does. The state, however, is genuine — that is what lets the flow get far
    // enough to ask.
    let state = start_login(&server.app, "slack").await;
    let response = finish_login(&server.app, "slack", "code-never-issued", &state).await;

    assert_eq!(location(&response), "/#error=unauthorized");
    assert_eq!(
        handoff(&response),
        Handoff::Error("unauthorized".to_string()),
        "a refused code must not hand back a token"
    );
    // The refusal names neither the provider's error code nor the input.
    let url = location(&response);
    for leak in ["invalid_code", "code-never-issued", "ok"] {
        assert!(!url.contains(leak), "the refusal leaked `{leak}`: {url}");
    }

    assert_eq!(
        idp.exchanges_of("code-never-issued"),
        1,
        "the exchange must actually have been attempted"
    );
    assert_eq!(server.oauth.session_count(), 0, "a session was minted");
}

/// An address the provider has not confirmed is not an identity: it would walk
/// straight through a domain allowlist and match an invitation by email. No
/// session, and no tenant provisioned for the person who presented it.
#[tokio::test(flavor = "multi_thread")]
async fn an_unverified_email_is_refused_and_provisions_nothing() {
    let (idp, server) = deployment(&[]).await;

    let error = sign_in_refused(
        &server,
        &idp,
        "slack",
        "code-mallory",
        unverified_slack_profile("U-MALLORY", "mallory@acme.example"),
    )
    .await;
    assert_eq!(error, "unauthorized");

    // The exchange *did* run — the refusal is ours, downstream of the provider
    // happily issuing a token for an unconfirmed address.
    assert_eq!(idp.exchanges_of("code-mallory"), 1);

    assert!(server
        .storage
        .get_tenant_by_slug("acme-example")
        .await
        .expect("lookup")
        .is_none());
    assert!(server
        .storage
        .list_tenants_for_user("slack:U-MALLORY")
        .await
        .expect("memberships")
        .is_empty());
}

/// On a deployment with an allowlist, a verified address outside it is refused
/// with the same bare code — the difference between "not verified" and "wrong
/// company" is exactly the probe this will not answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_domain_outside_the_allowlist_is_refused() {
    let (idp, server) = deployment(&["acme.example"]).await;

    // Inside the allowlist: this is the control that proves the allowlist is
    // what refused the other one, and not something incidental.
    let token = sign_in_ok(
        &server,
        &idp,
        "slack",
        "code-alice",
        slack_profile("U-ALICE", "alice@acme.example", None),
    )
    .await;
    assert_eq!(me(&server.app, &token).await["tenant"], "acme-example");

    for (code, email, subject) in [
        ("code-stranger", "stranger@gmail.com", "U-STRANGER"),
        // A subdomain is not the domain, and a suffix is not a match.
        ("code-sub", "eve@mail.acme.example", "U-SUB"),
        ("code-suffix", "eve@notacme.example", "U-SUFFIX"),
    ] {
        let error = sign_in_refused(
            &server,
            &idp,
            "slack",
            code,
            slack_profile(subject, email, None),
        )
        .await;
        assert_eq!(error, "unauthorized", "{email}");
        assert!(server
            .storage
            .list_tenants_for_user(&format!("slack:{subject}"))
            .await
            .expect("memberships")
            .is_empty());
    }

    // Exactly one session in the whole test: the allowed one.
    assert_eq!(server.oauth.session_count(), 1);
}

/// The one thing a refused sign-in must never leave behind: something that
/// works as a credential. Nothing in the redirect can be turned into one.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_a_refusal_hands_back_authenticates_anything() {
    let (idp, server) = deployment(&[]).await;

    let response = finish_login(&server.app, "slack", "code-nobody", &"f".repeat(64)).await;
    let url = location(&response);
    assert_eq!(url, "/#error=unauthorized");

    // Present the whole fragment, and the error code, as if they were tokens.
    for attempt in [&url[2..], "unauthorized", ""] {
        let response = get_with_token(&server.app, "/api/v1/auth/me", attempt).await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "`{attempt}` was accepted as a credential"
        );
    }
    assert_eq!(server.oauth.session_count(), 0);
    assert_eq!(idp.token_calls().len(), 0);
}
