//! # ever-async-server
//!
//! The HTTP surface of Ever Async: axum ingress webhooks, the dashboard
//! REST API under `/api/v1`, health, Prometheus metrics, and static
//! dashboard hosting. The server is a thin shell — every decision belongs to
//! [`ever_async_core::Pipeline`]; handlers only shape HTTP in and out.

mod api;
mod auth;
mod connections;
mod ingress;
mod oauth;

use std::path::Path as FsPath;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{header, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use tower_http::cors::{Any, CorsLayer};
use tower_http::services::ServeDir;
use tracing::{debug, warn};

use ever_async_core::{AsyncError, AuthConfig, DigestConfig, NudgeConfig, Pipeline, Result, Role};

use crate::auth::Caller;

/// Re-exported so a binary can build the SSO provider and hand it to
/// [`router_with_sso`] without naming the plugin crate itself.
pub use ever_async_auth_oauth::OAuthProvider;

/// Where the built dashboard lands, relative to the process working dir.
const DASHBOARD_DIST: &str = "packages/apps/dashboard/dist";

/// Content type of the Prometheus text exposition format, version 0.0.4 —
/// scrapers negotiate on this exact string, so it is not decorative.
const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Shared handler state. The pipeline carries registry, storage, and charter;
/// the digest config is the one thing it does not own, because delivery is
/// triggered by the operator rather than derived from stored state.
#[derive(Clone)]
pub struct AppState {
    pub(crate) pipeline: Arc<Pipeline>,
    /// The `[digest]` settings this process was started with. `POST
    /// /api/v1/digest/send` delivers exactly what the scheduled loop would.
    pub(crate) digest: Arc<DigestConfig>,
    /// The `[auth]` settings. Defaults to `local_trusted`, i.e. no login —
    /// the provider that would enforce anything else lives in the registry.
    pub(crate) auth: Arc<AuthConfig>,
    /// The OAuth SSO provider, when one is configured.
    ///
    /// Held concretely rather than as the registry's `dyn AuthProvider`,
    /// because the browser flow needs `authorize_url`, `exchange` and
    /// `mint_session` — none of which a trait built around "verify this
    /// credential" can express. `None` is the ordinary self-hosted shape and
    /// mounts no SSO routes at all.
    pub(crate) oauth: Option<Arc<OAuthProvider>>,
    pub(crate) connections: Option<Arc<connections::ConnectionManager>>,
}

/// Build the full router: ingress, health, metrics, `/api/v1`, dashboard
/// static files.
///
/// `auth` decides whether [`auth::authenticate`] is a gate or a pass-through.
/// With the default (`local_trusted`) every request resolves to the local board
/// principal, which is what makes authentication opt-in rather than a
/// migration.
///
/// Serves no SSO routes — see [`router_with_sso`] for a deployment that
/// configured `[auth.providers.oauth]`.
pub fn router(pipeline: Arc<Pipeline>, digest: DigestConfig, auth: AuthConfig) -> Router {
    router_with_sso(pipeline, digest, auth, None)
}

/// [`router`], plus the browser SSO flow when `sso` is `Some`.
///
/// Pass the very same [`OAuthProvider`] that was registered in the plugin
/// registry: the registry half verifies the session tokens it minted on every
/// later request, and this half is what mints them in the first place. Passing
/// `None` yields exactly [`router`] — no `/auth/oauth/…` routes and no
/// `/auth/switch-tenant`, so there is nothing to probe on a deployment that
/// does not use SSO.
pub fn router_with_sso(
    pipeline: Arc<Pipeline>,
    digest: DigestConfig,
    auth: AuthConfig,
    sso: Option<Arc<OAuthProvider>>,
) -> Router {
    let connections = pipeline.connections().map(|runtime| {
        Arc::new(connections::ConnectionManager::new(
            Arc::clone(runtime.storage()),
            runtime.cipher().clone(),
            runtime.clone(),
        ))
    });
    let state = AppState {
        pipeline,
        digest: Arc::new(digest),
        auth: Arc::new(auth),
        oauth: sso,
        connections,
    };

    // Asking for enforcement the process cannot deliver is a security
    // misconfiguration, not a detail: say so at the top of the log rather than
    // serving an open API that the operator believes is closed.
    if state.auth.mode.requires_authentication() && state.pipeline.registry().auth().is_none() {
        warn!(
            "[auth] mode is `authenticated` but no auth provider is registered — every route is \
             being served unauthenticated; set `[auth] provider` to a compiled-in provider"
        );
    }

    let supports_login = state
        .pipeline
        .registry()
        .auth()
        .is_some_and(|provider| provider.supports_login());

    // The dashboard dev server runs on another port, so /api/v1 — and only
    // /api/v1 — gets permissive CORS. Ingress stays same-origin: webhook
    // sources are servers, not browsers.
    let mut api = Router::new()
        .route("/status", get(api::status))
        .route("/charter", get(api::charter).put(api::put_charter))
        .route("/digest", get(api::digest))
        .route("/digest/send", post(api::send_digest))
        .route("/llm/models", get(api::llm_models))
        .route(
            "/policies/{channel}/{conversation}",
            get(api::get_policy).put(api::put_policy),
        )
        // Public: what the dashboard reads before it has any credential.
        .route("/auth/mode", get(auth::mode))
        // Protected: resolves to the local board principal when auth is off.
        .route("/auth/me", get(auth::me));

    // Mounted only when the provider actually issues sessions. A token-only
    // deployment serves no login route at all, so there is nothing to probe.
    if supports_login {
        api = api.route("/auth/login", post(auth::login));
    }

    if state.connections.is_some() {
        api = api
            .route(
                "/connections",
                get(connections::list).post(connections::create),
            )
            .route("/connections/{id}", axum::routing::put(connections::update))
            .route("/connections/{id}/test", post(connections::test));
    }

    // The SSO flow, mounted only when an OAuth provider was handed in. Both
    // browser routes are public (see `auth::PUBLIC_PREFIXES`); switching tenant
    // is not — it re-issues a session, which needs one to start with.
    if state.oauth.is_some() {
        api = api
            .route("/auth/oauth/{provider}/start", get(oauth::start))
            .route("/auth/oauth/{provider}/callback", get(oauth::callback))
            .route("/auth/switch-tenant", post(oauth::switch_tenant))
            .route("/tenants", post(oauth::create_tenant));
    }

    let api = api.layer(
        CorsLayer::new()
            .allow_origin(Any)
            .allow_methods([Method::GET, Method::PUT, Method::POST])
            .allow_headers(Any),
    );

    let app = Router::new()
        .route("/healthz", get(healthz))
        // Prometheus scrapes `/metrics` at the root by convention, so a
        // stock scrape config finds it with no path override. A scraper is
        // not a browser: it stays outside the CORS layer.
        .route("/metrics", get(metrics))
        .route("/ingress/{channel}", post(ingress::bare))
        .route("/ingress/{channel}/{*rest}", post(ingress::with_path))
        .route("/ingress/connections/{id}", post(ingress::connection_bare))
        .route("/ingress/connections/{id}/{*rest}", post(ingress::connection_with_path))
        .nest("/api/v1", api)
        // `route_layer`, not `layer`: authentication runs only for requests
        // that match a route, so an unknown path stays a 404 instead of
        // becoming a 401 that maps which paths exist — and the dashboard's
        // static files, mounted as the fallback below, stay reachable. A login
        // form has to load before anyone can log in; the data it then asks for
        // is what this layer guards.
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::authenticate,
        ));

    // Serve the built dashboard when it exists; otherwise point at the docs
    // instead of returning bare 404s for every page load.
    let app = if FsPath::new(DASHBOARD_DIST).is_dir() {
        app.fallback_service(ServeDir::new(DASHBOARD_DIST))
    } else {
        app.fallback(dashboard_missing)
    };

    app.with_state(state)
}

/// Bind `bind` (e.g. `0.0.0.0:8100`) and serve until ctrl-c. `digest` is the
/// configuration `POST /api/v1/digest/send` delivers with; `auth` decides
/// whether callers need a credential at all; `nudges` decides how much of the
/// pending queue survives this restart.
///
/// Delegates to [`run_with_sso`], which is where the background work is
/// started — so the two entry points cannot start it twice, and neither can
/// forget to.
pub async fn run(
    bind: &str,
    pipeline: Arc<Pipeline>,
    digest: DigestConfig,
    auth: AuthConfig,
    nudges: NudgeConfig,
) -> Result<()> {
    run_with_sso(bind, pipeline, digest, auth, None, nudges).await
}

/// [`run`], with the browser SSO flow mounted when `sso` is `Some` — the entry
/// point a binary that configured `[auth.providers.oauth]` calls.
///
/// **This is the one place the serve path starts background work.**
/// [`Pipeline::start_background`] re-arms the nudges that were pending when
/// this process (or its predecessor) stopped, and starts the digest loop if
/// `[digest] enabled` is set. It is called here rather than in [`run`] because
/// `run` delegates here: one call site, so a restart restores once, and a
/// deployment using SSO does not silently lose its pending queue.
///
/// [`router_with_sso`] deliberately does **not** do it. A router is built by
/// tests and by anything embedding the API; starting timers as a side effect of
/// constructing one would arm the fleet's nudges in processes that never meant
/// to serve.
pub async fn run_with_sso(
    bind: &str,
    pipeline: Arc<Pipeline>,
    digest: DigestConfig,
    auth: AuthConfig,
    sso: Option<Arc<OAuthProvider>>,
    nudges: NudgeConfig,
) -> Result<()> {
    // Before the listener: the restore is a storage read plus, for anything too
    // stale to send, one claim each. Doing it first means the first webhook of
    // the new process cannot race a half-restored schedule.
    let background = pipeline.start_background(digest.clone(), nudges).await;
    tracing::info!(
        restored = background.restored,
        dropped_stale = background.dropped_stale,
        digest_loop = background.digest.is_some(),
        "background work started"
    );

    let app = router_with_sso(pipeline, digest, auth, sso);
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .map_err(|e| AsyncError::Http(format!("bind {bind}: {e}{}", bind_hint(bind, &e))))?;
    tracing::info!(%bind, "ever-async server listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|e| AsyncError::Http(format!("serve: {e}")))
}

/// The sentence that turns a bind failure into something an operator can act
/// on, appended to the OS message.
///
/// Every one of these has been mistaken for something else in the field. The
/// Windows case is the worst: an excluded port range answers with a
/// *permissions* error rather than "address in use", so it reads as a firewall
/// or an antivirus problem, and the default `:8100` sits inside the range
/// Hyper-V/WinNAT reserves by default. Returns `""` when there is nothing
/// useful to add — a hint that is wrong is worse than none.
fn bind_hint(bind: &str, err: &std::io::Error) -> String {
    use std::io::ErrorKind;

    let port = bind
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok());

    match err.kind() {
        ErrorKind::PermissionDenied => {
            if cfg!(windows) {
                format!(
                    " — Windows refuses this port to non-elevated processes, which usually means \
                     it sits inside a reserved (excluded) port range; {} List them with \
                     `netsh interface ipv4 show excludedportrange protocol=tcp` and set \
                     `[server] bind` to a port outside every range shown.",
                    match port {
                        // The documented default, and the one that bites.
                        Some(8100) =>
                            "8100 is inside the 8080-8579 range Hyper-V/WinNAT commonly \
                                       reserves.",
                        _ => "the ranges are assigned dynamically, so they differ per machine.",
                    }
                )
            } else if port.is_some_and(|p| p < 1024) {
                " — ports below 1024 need root or CAP_NET_BIND_SERVICE. Bind a high port and let \
                 your reverse proxy publish 80/443, which is the documented deployment anyway."
                    .to_string()
            } else {
                String::new()
            }
        }
        ErrorKind::AddrInUse => {
            " — something is already listening there. Stop it, or set `[server] bind` to a free \
             port."
                .to_string()
        }
        ErrorKind::AddrNotAvailable => {
            " — that address does not belong to this host. Use `0.0.0.0` to listen on every \
             interface, or `127.0.0.1` for loopback only."
                .to_string()
        }
        _ => String::new(),
    }
}

/// Resolves on ctrl-c. If the signal handler cannot be installed the
/// future pends forever — never trigger shutdown by accident.
async fn shutdown_signal() {
    if let Err(e) = tokio::signal::ctrl_c().await {
        warn!(error = %e, "ctrl-c handler unavailable; running until killed");
        std::future::pending::<()>().await;
    }
}

async fn healthz() -> &'static str {
    "ok"
}

/// `GET /metrics` — every counter in Prometheus text exposition format.
///
/// Read-only, and carries no message content — but the counter labels do name
/// every configured channel and count every conversation, so it is **not** on
/// the public allowlist. In `local_trusted` mode (the default) a scraper still
/// needs no credential; in `authenticated` mode it presents one like any other
/// caller.
async fn metrics(State(state): State<AppState>, caller: Caller) -> Response {
    if let Some(refusal) = caller.deny(Role::Viewer, "metrics.read") {
        return refusal;
    }
    (
        [(header::CONTENT_TYPE, PROMETHEUS_CONTENT_TYPE)],
        state.pipeline.metrics().render_prometheus(),
    )
        .into_response()
}

/// The fallback when `packages/apps/dashboard/dist` is not there.
///
/// **404, not 200.** This handler catches every unrouted path, so a 200 would
/// make a mistyped API path (`/api/v1/statuss`) answer "success" with a body
/// about the dashboard — and would tell a probe pointed at `/` that a server
/// with no dashboard is fine. The explanatory body is the point; the status
/// code has to stay honest.
///
/// The build command is **pnpm**: this is a pnpm workspace (`pnpm-workspace.yaml`,
/// `packageManager: pnpm`), so `npm` in the package directory installs a second,
/// unlinked dependency tree instead of building.
async fn dashboard_missing() -> Response {
    (
        StatusCode::NOT_FOUND,
        "Ever Async dashboard is not built — run `pnpm install && pnpm --filter \
         @ever-async/dashboard build` from the repository root, which writes \
         packages/apps/dashboard/dist next to this server's working directory. \
         The API is unaffected: /healthz, /api/v1 and /ingress all work without it. \
         See https://docs-async.ever.co/self-hosting#the-dashboard.",
    )
        .into_response()
}

/// Map a core error onto a status code without echoing internals: callers
/// (webhook sources, browsers) get a category, the operator gets the log.
pub(crate) fn error_response(err: AsyncError) -> Response {
    match err {
        AsyncError::Verification(_) => (StatusCode::UNAUTHORIZED, "unauthorized").into_response(),
        // The detail is the discriminator between "no such user", "wrong
        // secret" and "expired session". It goes to the log and never to the
        // wire, so a caller cannot probe which one it was.
        AsyncError::Unauthorized(detail) => {
            debug!(%detail, "unauthorized");
            auth::unauthorized()
        }
        AsyncError::Forbidden { action, resource } => {
            debug!(%action, required = %resource, "forbidden");
            auth::forbidden()
        }
        AsyncError::NotFound(_) => (StatusCode::NOT_FOUND, "not found").into_response(),
        other => {
            warn!(error = %other, "request failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use ever_async_core::metrics::names;
    use ever_async_core::{
        chrono, ChannelPolicy, Charter, InboundEvent, MemoryStorage, PendingNudge, PluginRegistry,
        Storage, UserRef, DEFAULT_TENANT,
    };
    use tower::ServiceExt;

    /// Every test in this module runs with the shipped defaults — no auth
    /// provider, `local_trusted` mode — which is the deployment shape the
    /// optional-auth work must leave completely untouched.
    fn test_auth() -> AuthConfig {
        AuthConfig::default()
    }

    fn test_pipeline() -> Arc<Pipeline> {
        Pipeline::new(
            Arc::new(PluginRegistry::new()),
            Arc::new(MemoryStorage::new()),
            ChannelPolicy::default(),
            Charter::default(),
        )
    }

    fn test_router() -> Router {
        router(test_pipeline(), DigestConfig::default(), test_auth())
    }

    /// A top-level human message, enough for the pipeline to count an event.
    fn test_event() -> InboundEvent {
        InboundEvent {
            connection_id: None,
            tenant: ever_async_core::DEFAULT_TENANT.into(),
            channel: "slack".into(),
            workspace: "T1".into(),
            conversation: "C1".into(),
            message_id: "1111.2222".into(),
            thread_root: None,
            author: UserRef {
                id: "U1".into(),
                display_name: "Ada".into(),
                is_bot: false,
            },
            text: "Hi team, can I get some help please?".into(),
            links: vec![],
            mentions: vec![],
            is_edit: false,
            received_at: chrono::Utc::now(),
        }
    }

    #[tokio::test]
    async fn healthz_answers_ok() {
        let res = test_router()
            .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"ok");
    }

    #[tokio::test]
    async fn status_reports_empty_inventory() {
        let res = test_router()
            .oneshot(Request::get("/api/v1/status").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v, serde_json::json!({ "plugins": [] }));
    }

    #[tokio::test]
    async fn ingress_unknown_channel_is_404() {
        let res = test_router()
            .oneshot(
                Request::post("/ingress/nope")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn policy_put_then_get_roundtrips() {
        let app = test_router();
        let policy = ChannelPolicy {
            nudge_delay_secs: 42,
            ..ChannelPolicy::default()
        };

        let put = Request::put("/api/v1/policies/slack/C123")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&policy).unwrap()))
            .unwrap();
        let res = app.clone().oneshot(put).await.unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);

        let res = app
            .oneshot(
                Request::get("/api/v1/policies/slack/C123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let got: ChannelPolicy = serde_json::from_slice(&body).unwrap();
        assert_eq!(got, policy);
    }

    /// The test above always sends a complete body because it serializes a
    /// Rust struct. A human sends what the docs showed them — `{"enabled":
    /// false}` to silence a channel — and used to get `missing field
    /// 'nudge_delay_secs'`, then `missing field 'min_confidence'`, one round
    /// trip at a time, with `GET` answering `null` so there was nothing to
    /// copy. One refusal must carry the whole shape.
    #[tokio::test]
    async fn a_partial_policy_is_refused_with_the_whole_shape() {
        let res = test_router()
            .oneshot(
                Request::put("/api/v1/policies/slack/C123")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"enabled":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        // The example has to be a policy the server would actually accept —
        // otherwise the "edit this and send it back" advice is a dead end.
        let example: ChannelPolicy = serde_json::from_value(json["example"].clone())
            .expect("example must be a valid policy");
        assert_eq!(example, ChannelPolicy::default());

        // …and it has to read like something a human would type. Routing the
        // f32 through `serde_json::Value` widens it to f64 and prints 0.7 as
        // 0.699999988079071, which looks like a bug in the example itself.
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            text.contains("\"min_confidence\":0.7"),
            "min_confidence must not be printed widened: {text}"
        );

        // And every required field has to be named, not just the first one
        // serde tripped over.
        for field in [
            "enabled",
            "sensitivity",
            "nudge_delay_secs",
            "min_confidence",
        ] {
            assert!(
                json["example"].get(field).is_some(),
                "`{field}` must appear in the example shape"
            );
        }
    }

    #[tokio::test]
    async fn absent_policy_is_json_null() {
        let res = test_router()
            .oneshot(
                Request::get("/api/v1/policies/slack/C404")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"null");
    }

    /// A scrape must be parseable by Prometheus: the negotiated content type
    /// and a `# TYPE` line for the counter the processed event bumped.
    #[tokio::test]
    async fn metrics_renders_prometheus_after_an_event() {
        let pipeline = test_pipeline();
        let app = router(Arc::clone(&pipeline), DigestConfig::default(), test_auth());
        Arc::clone(&pipeline)
            .process_event(test_event())
            .await
            .unwrap();

        let res = app
            .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let content_type = res
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(
            content_type.starts_with("text/plain") && content_type.contains("version=0.0.4"),
            "scrapers negotiate on the exposition content type, got: {content_type}"
        );

        let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            text.contains("# TYPE "),
            "exposition needs a TYPE line, got: {text}"
        );
        assert!(
            text.contains("ever_async_events_total{channel=\"slack\"} 1"),
            "the processed event must be counted, got: {text}"
        );
    }

    /// An idle deployment (no channel connected, nothing counted) must still
    /// answer a scrape with samples. It used to answer `200` with an empty
    /// body, which vmagent records as `up == 1` and zero samples.
    #[tokio::test]
    async fn metrics_is_never_an_empty_body() {
        let res = test_router()
            .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            text.lines()
                .any(|l| l.starts_with("ever_async_build_info{version=\"") && l.ends_with("} 1")),
            "an idle scrape must carry the build-info sample, got: {text:?}"
        );
    }

    #[tokio::test]
    async fn charter_put_then_get_roundtrips() {
        let app = test_router();
        let charter = Charter {
            rules: vec![
                "Link the ticket you are talking about.".to_string(),
                "Say what you need and by when.".to_string(),
            ],
        };

        let put = Request::put("/api/v1/charter")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&charter).unwrap()))
            .unwrap();
        let res = app.clone().oneshot(put).await.unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);

        let res = app
            .clone()
            .oneshot(Request::get("/api/v1/charter").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let got: Charter = serde_json::from_slice(&body).unwrap();
        assert_eq!(got, charter);

        // A rules-less charter would leave every nudge with nothing to cite.
        let empty = Request::put("/api/v1/charter")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"rules":[]}"#))
            .unwrap();
        let res = app.clone().oneshot(empty).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);

        let overlong = serde_json::json!({ "rules": ["x".repeat(501)] }).to_string();
        let res = app
            .clone()
            .oneshot(
                Request::put("/api/v1/charter")
                    .header("content-type", "application/json")
                    .body(Body::from(overlong))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);

        // Neither rejection may have disturbed what is stored.
        let res = app
            .oneshot(Request::get("/api/v1/charter").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let got: Charter = serde_json::from_slice(&body).unwrap();
        assert_eq!(got, charter);
    }

    /// With no provider configured the picker gets an empty list, not an
    /// error: heuristics-only is a supported way to run.
    #[tokio::test]
    async fn llm_models_without_a_provider_is_an_empty_list() {
        let res = test_router()
            .oneshot(
                Request::get("/api/v1/llm/models")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v, serde_json::json!({ "models": [] }));
    }

    /// Nothing is configured to deliver to, so the digest succeeds trivially —
    /// what matters is that the route accepts and answers 202.
    #[tokio::test]
    async fn digest_send_is_accepted() {
        let res = test_router()
            .oneshot(
                Request::post("/api/v1/digest/send")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::ACCEPTED);
    }

    /// With no built dashboard the fallback catches **every** unrouted path,
    /// so it must not answer 200: a mistyped API path would report success
    /// with a body about the dashboard, and a probe on `/` would call a
    /// server with no dashboard healthy. The explanatory body stays.
    ///
    /// Skipped when a `dist` happens to exist in the working directory, where
    /// `ServeDir` is mounted instead and this handler is not in the router.
    #[tokio::test]
    async fn unrouted_paths_are_404_with_the_build_instructions() {
        if FsPath::new(DASHBOARD_DIST).is_dir() {
            return;
        }
        for path in ["/", "/api/v1/statuss", "/nope"] {
            let res = test_router()
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::NOT_FOUND,
                "{path} must not report success"
            );
            let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
                .await
                .unwrap();
            let text = String::from_utf8(body.to_vec()).unwrap();
            // This is a pnpm workspace; `npm` in the package directory builds
            // nothing and installs a second dependency tree.
            assert!(text.contains("pnpm"), "{path}: {text}");
            assert!(!text.contains("npm run build"), "{path}: {text}");
        }
    }

    /// **The serve path must restore the pending queue.** `start_background`
    /// used to have zero call sites — it was written, tested, documented, and
    /// never called — so every deploy silently dropped every pending nudge.
    /// This asserts the wiring from the outside: start the real `run`, and
    /// watch it act on a row that was already in storage.
    ///
    /// It uses the *stale* branch deliberately. That branch needs no channel
    /// plugin and no timer to elapse, so a pass means exactly one thing: the
    /// serve path read the table, judged the row, and consumed it.
    ///
    /// Port `0` lets the OS pick, which keeps the test off Windows' reserved
    /// 8080-8579 range (where a bind fails with a *permissions* error).
    #[tokio::test]
    async fn the_serve_path_restores_the_pending_queue() {
        let storage = Arc::new(MemoryStorage::new());
        let pipeline = Pipeline::new(
            Arc::new(PluginRegistry::new()),
            Arc::clone(&storage) as Arc<dyn Storage>,
            ChannelPolicy::default(),
            Charter::default(),
        );

        // Three days overdue: past any sane cutoff, so the restore has to
        // decide about it rather than just re-arming a timer.
        let due_at = chrono::Utc::now() - chrono::Duration::days(3);
        storage
            .save_pending_nudge(
                DEFAULT_TENANT,
                &PendingNudge {
                    connection_id: None,
                    tenant: DEFAULT_TENANT.into(),
                    message_key: "slack:C1:1.1".into(),
                    channel: "slack".into(),
                    workspace: "T1".into(),
                    conversation: "C1".into(),
                    message_id: "1.1".into(),
                    author_id: "U1".into(),
                    text: "I finished the PR".into(),
                    reasons: vec!["no link".into()],
                    scheduled_at: due_at - chrono::Duration::seconds(150),
                    due_at,
                },
            )
            .await
            .unwrap();

        let server = tokio::spawn(run(
            "127.0.0.1:0",
            Arc::clone(&pipeline),
            DigestConfig::default(),
            test_auth(),
            NudgeConfig::default(),
        ));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while pipeline
            .metrics()
            .get(names::NUDGES_STALE_DROPPED_TOTAL, &[])
            == 0
        {
            assert!(
                std::time::Instant::now() < deadline,
                "serving never restored the pending queue (server finished early: {})",
                server.is_finished()
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        assert!(
            storage.load_pending_nudges().await.unwrap().is_empty(),
            "the restored row must be consumed, not left for the next boot"
        );
        server.abort();
    }

    /// A bind failure has to say what to do next. The Windows excluded-port
    /// range is the case that costs people an afternoon: it answers with a
    /// *permissions* error, not "address in use", so it reads as a firewall
    /// problem — and the default port 8100 sits inside the range WinNAT
    /// reserves out of the box.
    #[test]
    fn a_refused_bind_says_what_to_do_next() {
        use std::io::{Error, ErrorKind};

        let denied = bind_hint("0.0.0.0:8100", &Error::from(ErrorKind::PermissionDenied));
        if cfg!(windows) {
            assert!(denied.contains("excludedportrange"), "{denied}");
            assert!(denied.contains("8080-8579"), "{denied}");
        }

        let taken = bind_hint("0.0.0.0:8100", &Error::from(ErrorKind::AddrInUse));
        assert!(taken.contains("already listening"), "{taken}");

        let wrong_host = bind_hint("10.9.9.9:8100", &Error::from(ErrorKind::AddrNotAvailable));
        assert!(
            wrong_host.contains("does not belong to this host"),
            "{wrong_host}"
        );

        // No guess is better than a wrong one.
        assert!(bind_hint("0.0.0.0:8100", &Error::from(ErrorKind::Other)).is_empty());
    }

    /// On Unix the same `PermissionDenied` means a privileged port, and the
    /// advice is the opposite of the Windows one — so it keys off the port.
    #[cfg(unix)]
    #[test]
    fn a_privileged_port_is_named_as_such() {
        use std::io::{Error, ErrorKind};

        let low = bind_hint("0.0.0.0:80", &Error::from(ErrorKind::PermissionDenied));
        assert!(low.contains("CAP_NET_BIND_SERVICE"), "{low}");
        assert!(bind_hint("0.0.0.0:8100", &Error::from(ErrorKind::PermissionDenied)).is_empty());
    }
}
