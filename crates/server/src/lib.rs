//! # ever-async-server
//!
//! The HTTP surface of Ever Async: axum ingress webhooks, the dashboard
//! REST API under `/api/v1`, health, Prometheus metrics, and static
//! dashboard hosting. The server is a thin shell — every decision belongs to
//! [`ever_async_core::Pipeline`]; handlers only shape HTTP in and out.

mod api;
mod ingress;

use std::path::Path as FsPath;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{header, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use tower_http::cors::{Any, CorsLayer};
use tower_http::services::ServeDir;
use tracing::warn;

use ever_async_core::{AsyncError, DigestConfig, Pipeline, Result};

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
}

/// Build the full router: ingress, health, metrics, `/api/v1`, dashboard
/// static files.
pub fn router(pipeline: Arc<Pipeline>, digest: DigestConfig) -> Router {
    // The dashboard dev server runs on another port, so /api/v1 — and only
    // /api/v1 — gets permissive CORS. Ingress stays same-origin: webhook
    // sources are servers, not browsers.
    let api = Router::new()
        .route("/status", get(api::status))
        .route("/charter", get(api::charter).put(api::put_charter))
        .route("/digest", get(api::digest))
        .route("/digest/send", post(api::send_digest))
        .route("/llm/models", get(api::llm_models))
        .route(
            "/policies/{channel}/{conversation}",
            get(api::get_policy).put(api::put_policy),
        )
        .layer(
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
        .nest("/api/v1", api);

    // Serve the built dashboard when it exists; otherwise point at the docs
    // instead of returning bare 404s for every page load.
    let app = if FsPath::new(DASHBOARD_DIST).is_dir() {
        app.fallback_service(ServeDir::new(DASHBOARD_DIST))
    } else {
        app.fallback(dashboard_missing)
    };

    app.with_state(AppState {
        pipeline,
        digest: Arc::new(digest),
    })
}

/// Bind `bind` (e.g. `0.0.0.0:8100`) and serve until ctrl-c. `digest` is the
/// configuration `POST /api/v1/digest/send` delivers with.
pub async fn run(bind: &str, pipeline: Arc<Pipeline>, digest: DigestConfig) -> Result<()> {
    let app = router(pipeline, digest);
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .map_err(|e| AsyncError::Http(format!("bind {bind}: {e}")))?;
    tracing::info!(%bind, "ever-async server listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|e| AsyncError::Http(format!("serve: {e}")))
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
/// Unauthenticated and read-only, like the rest of the scrape surface;
/// counter names and label values carry no message content.
async fn metrics(State(state): State<AppState>) -> Response {
    (
        [(header::CONTENT_TYPE, PROMETHEUS_CONTENT_TYPE)],
        state.pipeline.metrics().render_prometheus(),
    )
        .into_response()
}

async fn dashboard_missing() -> &'static str {
    "Ever Async dashboard is not built — run `npm run build` in packages/apps/dashboard, \
     or see https://github.com/ever-co/ever-async#dashboard."
}

/// Map a core error onto a status code without echoing internals: callers
/// (webhook sources, browsers) get a category, the operator gets the log.
pub(crate) fn error_response(err: AsyncError) -> Response {
    match err {
        AsyncError::Verification(_) => (StatusCode::UNAUTHORIZED, "unauthorized").into_response(),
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
    use ever_async_core::{
        chrono, ChannelPolicy, Charter, InboundEvent, MemoryStorage, PluginRegistry, UserRef,
    };
    use tower::ServiceExt;

    fn test_pipeline() -> Arc<Pipeline> {
        Pipeline::new(
            Arc::new(PluginRegistry::new()),
            Arc::new(MemoryStorage::new()),
            ChannelPolicy::default(),
            Charter::default(),
        )
    }

    fn test_router() -> Router {
        router(test_pipeline(), DigestConfig::default())
    }

    /// A top-level human message, enough for the pipeline to count an event.
    fn test_event() -> InboundEvent {
        InboundEvent {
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
        let app = router(Arc::clone(&pipeline), DigestConfig::default());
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
}
