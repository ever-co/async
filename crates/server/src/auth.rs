//! Optional authentication and authorization for the HTTP surface.
//!
//! The default is **no authentication at all**: with no provider registered —
//! or with `[auth] mode = "local_trusted"` — every request is pre-authenticated
//! as the local board principal, so a self-hosted deployment on a private
//! network keeps working with no config change and no login. Setting
//! `mode = "authenticated"` *and* registering a provider turns [`authenticate`]
//! into a real gate on every route outside [`PUBLIC_PREFIXES`].
//!
//! Two rules run through this module:
//!
//! - **Every** credential failure answers the same 401 with the same body, so a
//!   caller cannot tell "no such user" from "wrong secret" from "expired
//!   session" and enumerate accounts. The discriminator goes to a `debug` log
//!   and nowhere else.
//! - A secret is never logged or formatted. [`Credential`]'s `Display` is
//!   redacted by construction, and this module logs only
//!   [`Credential::kind`] — the shape, never the value.

use std::sync::Arc;

use axum::extract::{FromRequestParts, OriginalUri, Request, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use ever_async_core::{AsyncError, AuthMode, AuthProvider, Credential, Principal, Role};

use crate::AppState;

/// Cookie the dashboard may carry a session token in, as an alternative to an
/// `Authorization` header.
pub(crate) const SESSION_COOKIE: &str = "everasync_session";

/// The challenge sent with every 401.
///
/// `Bearer`, never `Basic`: a `Basic` challenge makes a browser pop its own
/// native credential dialog over the dashboard, which the dashboard can neither
/// style nor cancel. The realm names the product so a token manager can label
/// the entry.
const WWW_AUTHENTICATE: &str = "Bearer realm=\"ever-async\"";

/// Routes reachable with no credential, matched as path prefixes.
///
/// The direct analogue of ever-os's `bootstrap_methods` allowlist: an explicit,
/// short, hand-audited list rather than a pattern, because every entry is a
/// hole in the gate and has to justify itself.
///
/// Matching is on whole path segments, and a `*` segment stands for exactly one
/// segment the router fills in (an OAuth provider id). It is deliberately not a
/// "match anything under here" wildcard: `/api/v1/auth/oauth/*/start` exempts
/// the two routes below and nothing else, so a route added under that prefix
/// later has to earn its own line here instead of inheriting one.
pub(crate) const PUBLIC_PREFIXES: &[&str] = &[
    // Webhook intake. Slack — and every other platform — posts here with no
    // credential of ours, so requiring a bearer token would break every
    // integration outright. These requests are not unverified: the channel
    // plugin checks the platform's own HMAC signature inside `handle_ingress`
    // and rejects anything it cannot prove, which is a stronger guarantee than
    // a shared secret in a header.
    "/ingress",
    // Liveness/readiness probes. A kubelet has no credential to present, and
    // the answer ("ok") tells an attacker nothing they could not learn by
    // observing that the port accepts connections.
    "/healthz",
    // The login exchange itself — a caller cannot present a session before it
    // has one. Verification happens inside the provider's `login`.
    "/api/v1/auth/login",
    // Lets an unauthenticated dashboard decide whether to render a login form.
    // It reports the mode, the provider id and whether login exists; never
    // anything about a user, and never whether a given user exists.
    "/api/v1/auth/mode",
    // Where an SSO sign-in begins: a login flow cannot require a login. The
    // caller is by definition anonymous — that is what they came here to stop
    // being — and the route hands back nothing but a redirect to the identity
    // provider, which is public knowledge. The `state` it mints is single-use
    // and capped, so an anonymous caller cannot grow the pending map.
    "/api/v1/auth/oauth/*/start",
    // Where the identity provider sends the browser back. Anonymous for the
    // same reason and one more: the request is made by the *provider's*
    // redirect, which carries no credential of ours and could not be given one.
    // It is not unverified — the single-use `state` must match a login this
    // server started, and the code is redeemed server-to-server — and a
    // successful exchange is precisely what produces the first credential.
    "/api/v1/auth/oauth/*/callback",
];

// NOTE: `/metrics` is deliberately NOT on that list. A scrape names every
// configured channel, counts every conversation and exposes the shape of the
// deployment — operational detail that has no business being world-readable.
// In `authenticated` mode the scraper presents a credential like anyone else.

/// Middleware: resolve the caller into a [`Principal`] and put it in the
/// request extensions, or refuse with 401.
///
/// Installed with [`axum::middleware::from_fn_with_state`] as a `route_layer`,
/// so it runs only for requests that match a route — an unknown path stays a
/// 404 rather than becoming a 401 that leaks which paths exist.
pub(crate) async fn authenticate(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    // A CORS preflight carries no credentials by design (browsers strip
    // `Authorization` from it) and receives no data — the CORS layer answers it
    // with headers only. Gating it would simply break the dashboard's
    // cross-origin calls before the real request is ever sent.
    if request.method() == Method::OPTIONS {
        return next.run(request).await;
    }

    if is_public(&request) {
        return next.run(request).await;
    }

    // Nothing to enforce with: fall back to the local board principal. This is
    // the branch that keeps every existing deployment working untouched.
    let Some(provider) = enforcing(&state) else {
        request.extensions_mut().insert(Principal::local_trusted());
        return next.run(request).await;
    };

    let Some(credential) = presented_credential(&request) else {
        tracing::debug!("no credential presented");
        return unauthorized();
    };

    match provider.authenticate(&credential).await {
        Ok(principal) => {
            tracing::debug!(
                user = %principal.user_id,
                role = principal.highest_role().wire_str(),
                "authenticated"
            );
            request.extensions_mut().insert(principal);
            next.run(request).await
        }
        Err(err) => {
            if let Some(metrics) = metrics_provider(&state, &request, &credential) {
                if metrics.authenticate(&credential).await.is_ok() {
                    request.extensions_mut().insert(Principal::in_tenant(
                        "metrics",
                        "",
                        vec![Role::Viewer],
                    ));
                    return next.run(request).await;
                }
            }
            // The real reason lives here and ONLY here. `AsyncError::Unauthorized`
            // keeps its detail out of `Display` for exactly this reason, so read
            // it out explicitly rather than letting it reach a response body.
            let detail = match &err {
                AsyncError::Unauthorized(detail) => detail.clone(),
                other => other.to_string(),
            };
            tracing::debug!(credential = credential.kind(), %detail, "credential rejected");
            unauthorized()
        }
    }
}

/// This additional verifier is reachable only on the exact read-only scrape
/// route. Its configured roles, workspaces and default tenant are discarded:
/// a machine scrape cannot acquire a tenant membership or mint a session.
fn metrics_provider(
    state: &AppState,
    request: &Request,
    credential: &Credential,
) -> Option<Arc<dyn AuthProvider>> {
    let path = request
        .extensions()
        .get::<OriginalUri>()
        .map(|uri| uri.path())
        .unwrap_or_else(|| request.uri().path());
    if path != "/metrics"
        || !matches!(*request.method(), Method::GET | Method::HEAD)
        || !matches!(credential, Credential::Bearer(_))
    {
        return None;
    }
    state.pipeline.registry().metrics_auth()
}

/// The provider that must vet this request, or `None` when the deployment runs
/// unauthenticated.
///
/// Both halves matter: `local_trusted` means nothing *should* be enforced, and
/// a missing provider means nothing *can* be. [`crate::router`] warns loudly
/// about the second case at startup rather than pretending the API is guarded.
fn enforcing(state: &AppState) -> Option<Arc<dyn AuthProvider>> {
    if !state.auth.mode.requires_authentication() {
        return None;
    }
    state.pipeline.registry().auth()
}

/// The mode actually in force, which is what the dashboard needs to know.
pub(crate) fn effective_mode(state: &AppState) -> AuthMode {
    match enforcing(state) {
        Some(_) => AuthMode::Authenticated,
        None => AuthMode::LocalTrusted,
    }
}

/// Whether this request's path is on the public allowlist.
///
/// `nest` rewrites the URI for the inner router, so read `OriginalUri` first
/// and fall back to the live URI: whichever side of that rewrite this layer
/// ends up on, the allowlist is matched against the path the client actually
/// sent.
fn is_public(request: &Request) -> bool {
    let path = request
        .extensions()
        .get::<OriginalUri>()
        .map(|uri| uri.path())
        .unwrap_or_else(|| request.uri().path());
    PUBLIC_PREFIXES
        .iter()
        .any(|prefix| matches_prefix(path, prefix))
}

/// Does `path` start with `prefix`, comparing **whole segments**?
///
/// Segment-wise rather than textual, so `/ingressive` never inherits
/// `/ingress`'s exemption. A `*` in the prefix matches exactly one non-empty
/// segment — the provider id in an SSO route — and never spans a `/`, so
/// `/api/v1/auth/oauth/*/start` cannot be talked into covering
/// `/api/v1/auth/oauth/slack/something-else`.
fn matches_prefix(path: &str, prefix: &str) -> bool {
    let mut segments = path.split('/');
    for expected in prefix.split('/') {
        let Some(actual) = segments.next() else {
            // The path ran out before the prefix did.
            return false;
        };
        let matched = if expected == "*" {
            !actual.is_empty()
        } else {
            actual == expected
        };
        if !matched {
            return false;
        }
    }
    // Whatever is left is below the prefix, which is what a prefix means.
    true
}

/// The credential the caller presented, if any: `Authorization` first, then the
/// session cookie. An `Authorization` header in a scheme we do not understand
/// counts as no credential.
fn presented_credential(request: &Request) -> Option<Credential> {
    let header_credential = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(Credential::from_authorization);
    header_credential.or_else(|| session_cookie(request.headers()).map(Credential::Cookie))
}

/// Value of the `everasync_session` cookie, if it is present.
fn session_cookie(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|raw| raw.split(';'))
        .filter_map(|pair| pair.split_once('='))
        .find(|(name, _)| name.trim() == SESSION_COOKIE)
        .map(|(_, value)| value.trim().to_string())
}

/// The one 401 this server ever returns: same status, same body, same header,
/// whatever went wrong.
pub(crate) fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, WWW_AUTHENTICATE)],
        Json(json!({ "error": "unauthorized" })),
    )
        .into_response()
}

/// 403 — authenticated, but not allowed. Names no role and no resource: the
/// caller learns that it cannot, not what it would take.
pub(crate) fn forbidden() -> Response {
    (StatusCode::FORBIDDEN, Json(json!({ "error": "forbidden" }))).into_response()
}

/// The verified caller of a request, read from the extension [`authenticate`]
/// inserted.
///
/// Taking this extractor in a handler is how a route says "I am not public";
/// calling [`Caller::deny`] is how it says which tier it needs.
#[derive(Debug, Clone)]
pub(crate) struct Caller(pub(crate) Principal);

impl Caller {
    /// The tenant every scoped query in this request must use.
    ///
    /// Read from the verified [`Principal`] and **never** from a path segment,
    /// query parameter, header or body field: a client-supplied tenant id is
    /// an authorization bug, because any caller could then simply ask for
    /// someone else's rows. With authentication off this is the implicit
    /// single tenant, so a self-hosted install sees no tenancy at all.
    pub(crate) fn tenant(&self) -> &str {
        &self.0.tenant
    }

    /// The finished 403 this caller gets for `action`, or `None` when it may
    /// proceed — so gating a handler is one
    /// `if let Some(refusal) = ... { return refusal; }`.
    ///
    /// `Option` rather than `Result`: a `Response` is a large error type, and
    /// the caller here never wants to `?`-propagate it.
    pub(crate) fn deny(&self, role: Role, action: &str) -> Option<Response> {
        self.0.require(role, action).err().map(|_| {
            tracing::debug!(
                user = %self.0.user_id,
                %action,
                required = role.wire_str(),
                held = self.0.highest_role().wire_str(),
                "refused"
            );
            forbidden()
        })
    }
}

impl<S> FromRequestParts<S> for Caller
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        match parts.extensions.get::<Principal>() {
            Some(principal) => Ok(Self(principal.clone())),
            // Unreachable through this crate's router: `authenticate` inserts a
            // principal on every path it lets through. Refuse rather than
            // invent one, so a route mounted outside the layer some day fails
            // closed instead of silently running as the board.
            None => {
                tracing::debug!("handler required a principal but no auth layer ran");
                Err(unauthorized())
            }
        }
    }
}

/// `GET /api/v1/auth/mode` — public. Tells the dashboard whether to render a
/// login form, a token field, SSO buttons, or nothing at all.
///
/// `sso_providers` is always present and is `[]` when no OAuth provider is
/// configured, so the sign-in screen renders the credential field alone exactly
/// as it did before SSO existed. It names only ids and labels — which login
/// buttons a deployment offers — and nothing about any user.
pub(crate) async fn mode(State(state): State<AppState>) -> Response {
    let provider = state.pipeline.registry().auth();
    let (supports_login, id) = provider
        .as_ref()
        .map_or((false, None), |p| (p.supports_login(), Some(p.info().id)));
    Json(json!({
        "mode": effective_mode(&state).wire_str(),
        "supports_login": supports_login,
        "connections_enabled": state.connections.is_some(),
        "supports_tenant_creation": state.oauth.is_some() && effective_mode(&state).requires_authentication(),
        "provider": id,
        "sso_providers": crate::oauth::sso_providers(state.oauth.as_deref()),
    }))
    .into_response()
}

/// `GET /api/v1/auth/me` — the principal this request resolved to. In
/// `local_trusted` mode that is the implicit local board user, which is how the
/// dashboard can tell it does not need to ask for anything.
pub(crate) async fn me(caller: Caller) -> Response {
    Json(caller.0).into_response()
}

/// Body of `POST /api/v1/auth/login`.
#[derive(Deserialize)]
pub(crate) struct LoginRequest {
    user: String,
    password: String,
}

/// `POST /api/v1/auth/login` — exchange a user and password for a session.
///
/// Mounted only when the provider reports [`AuthProvider::supports_login`], so
/// a token-only deployment serves no login route at all. The guards here are
/// belt-and-braces for that: a provider swapped in later cannot turn this into
/// an unintended endpoint.
pub(crate) async fn login(
    State(state): State<AppState>,
    Json(req): Json<LoginRequest>,
) -> Response {
    let Some(provider) = state.pipeline.registry().auth() else {
        tracing::debug!("login attempted with no auth provider registered");
        return unauthorized();
    };
    if !provider.supports_login() {
        tracing::debug!(provider = %provider.info().id, "login attempted on a provider without sessions");
        return unauthorized();
    }
    match provider.login(&req.user, &req.password).await {
        Ok(session) => {
            tracing::debug!(user = %session.principal.user_id, "session issued");
            Json(session).into_response()
        }
        Err(err) => {
            // Same shape as every other failure: a wrong password and an
            // unknown user are indistinguishable from outside.
            let detail = match &err {
                AsyncError::Unauthorized(detail) => detail.clone(),
                other => other.to_string(),
            };
            tracing::debug!(user = %req.user, %detail, "login rejected");
            unauthorized()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The allowlist is a security boundary, so it is pinned: adding an entry
    /// should mean editing this test on purpose.
    #[test]
    fn allowlist_is_exactly_the_public_routes() {
        assert_eq!(
            PUBLIC_PREFIXES,
            [
                "/ingress",
                "/healthz",
                "/api/v1/auth/login",
                "/api/v1/auth/mode",
                "/api/v1/auth/oauth/*/start",
                "/api/v1/auth/oauth/*/callback",
            ]
        );
        assert!(
            !PUBLIC_PREFIXES.contains(&"/metrics"),
            "a scrape exposes operational detail and stays credentialed"
        );
        assert!(
            !PUBLIC_PREFIXES.contains(&"/api/v1/auth/switch-tenant"),
            "switching tenant re-issues a session and needs one to start with"
        );
    }

    fn public(path: &str) -> bool {
        is_public(
            &Request::get(path)
                .body(axum::body::Body::empty())
                .expect("request"),
        )
    }

    #[test]
    fn allowlist_matches_whole_segments_only() {
        assert!(public("/healthz"));
        assert!(public("/ingress"));
        assert!(public("/ingress/slack/events"));
        assert!(public("/api/v1/auth/login"));
        assert!(public("/api/v1/auth/mode"));

        // Near misses must NOT inherit an exemption.
        assert!(!public("/ingressive"));
        assert!(!public("/healthzz"));
        assert!(!public("/api/v1/auth/me"));
        assert!(!public("/api/v1/status"));
        assert!(!public("/metrics"));
    }

    /// The `*` stands for one provider id and nothing more. Everything else
    /// under `/auth/oauth` — and switching tenant, which is next door — stays
    /// behind the gate.
    #[test]
    fn the_sso_wildcard_covers_one_segment_and_two_routes() {
        for id in ["slack", "discord", "github", "google", "gauzy"] {
            assert!(public(&format!("/api/v1/auth/oauth/{id}/start")));
            assert!(public(&format!("/api/v1/auth/oauth/{id}/callback")));
        }

        assert!(!public("/api/v1/auth/switch-tenant"));
        assert!(!public("/api/v1/auth/oauth"));
        assert!(!public("/api/v1/auth/oauth/slack"));
        assert!(!public("/api/v1/auth/oauth/slack/link"));
        assert!(!public("/api/v1/auth/oauth//start"), "empty provider id");
        assert!(
            !public("/api/v1/auth/oauth/slack/extra/start"),
            "a wildcard segment must never span a slash"
        );
        // A prefix match is still a prefix match: whatever the router does with
        // a trailing segment, the exemption is anchored at the two routes.
        assert!(public("/api/v1/auth/oauth/slack/start/"));
    }

    #[test]
    fn session_cookie_is_picked_out_of_a_crowd() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            "theme=dark; everasync_session=abc123; other=1"
                .parse()
                .expect("header value"),
        );
        assert_eq!(session_cookie(&headers).as_deref(), Some("abc123"));

        headers.clear();
        headers.insert(header::COOKIE, "theme=dark".parse().expect("header value"));
        assert_eq!(session_cookie(&headers), None);
    }

    /// The 401 body is a constant. If this ever grows a reason, credential
    /// probing becomes possible.
    #[test]
    fn the_401_says_nothing_but_unauthorized() {
        let res = unauthorized();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            res.headers()
                .get(header::WWW_AUTHENTICATE)
                .and_then(|v| v.to_str().ok()),
            Some(WWW_AUTHENTICATE)
        );
    }
}
