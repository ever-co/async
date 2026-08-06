//! # ever-async-server
//!
//! The HTTP surface of Ever Async: axum ingress webhooks, the dashboard
//! REST API under `/api/v1`, health, and static dashboard hosting. The
//! server is a thin shell — every decision belongs to
//! [`ever_async_core::Pipeline`]; handlers only shape HTTP in and out.

mod api;
mod ingress;

use std::path::Path as FsPath;
use std::sync::Arc;

use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use tower_http::cors::{Any, CorsLayer};
use tower_http::services::ServeDir;
use tracing::warn;

use ever_async_core::{AsyncError, Pipeline, Result};

/// Where the built dashboard lands, relative to the process working dir.
const DASHBOARD_DIST: &str = "packages/apps/dashboard/dist";

/// Shared handler state — the pipeline already carries registry, storage,
/// and charter, so it is the only field.
#[derive(Clone)]
pub struct AppState {
    pub(crate) pipeline: Arc<Pipeline>,
}

/// Build the full router: ingress, health, `/api/v1`, dashboard static files.
pub fn router(pipeline: Arc<Pipeline>) -> Router {
    // The dashboard dev server runs on another port, so /api/v1 — and only
    // /api/v1 — gets permissive CORS. Ingress stays same-origin: webhook
    // sources are servers, not browsers.
    let api = Router::new()
        .route("/status", get(api::status))
        .route("/charter", get(api::charter))
        .route("/digest", get(api::digest))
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

    app.with_state(AppState { pipeline })
}

/// Bind `bind` (e.g. `0.0.0.0:8100`) and serve until ctrl-c.
pub async fn run(bind: &str, pipeline: Arc<Pipeline>) -> Result<()> {
    let app = router(pipeline);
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
    use ever_async_core::{ChannelPolicy, Charter, MemoryStorage, PluginRegistry};
    use tower::ServiceExt;

    fn test_router() -> Router {
        let pipeline = Pipeline::new(
            Arc::new(PluginRegistry::new()),
            Arc::new(MemoryStorage::new()),
            ChannelPolicy::default(),
            Charter::default(),
        );
        router(pipeline)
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
}
