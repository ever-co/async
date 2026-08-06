//! `/api/v1` — the dashboard's read-and-tune surface.
//!
//! Read endpoints report what the pipeline knows (plugins, charter,
//! digest counters); the policies pair is the only write, storing a full
//! [`ChannelPolicy`] per channel + conversation.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use ever_async_core::ChannelPolicy;

use crate::{error_response, AppState};

/// `GET /api/v1/status` — everything registered, for the plugins panel.
pub(crate) async fn status(State(state): State<AppState>) -> Response {
    Json(json!({ "plugins": state.pipeline.registry().inventory() })).into_response()
}

/// `GET /api/v1/charter` — the team's async-communication rules.
pub(crate) async fn charter(State(state): State<AppState>) -> Response {
    Json(json!({ "rules": state.pipeline.charter().rules })).into_response()
}

#[derive(Deserialize)]
pub(crate) struct DigestQuery {
    days: Option<i64>,
}

/// `GET /api/v1/digest?days=N` — counters for the value-proof loop.
/// Defaults to 7 days; clamped to 1..=90.
pub(crate) async fn digest(
    State(state): State<AppState>,
    Query(q): Query<DigestQuery>,
) -> Response {
    let days = q.days.unwrap_or(7).clamp(1, 90);
    match state.pipeline.digest(days).await {
        Ok(counters) => Json(counters).into_response(),
        Err(e) => error_response(e),
    }
}

/// `GET /api/v1/policies/{channel}/{conversation}` — the stored policy, or
/// JSON `null` when none is stored (the client falls back to defaults).
pub(crate) async fn get_policy(
    State(state): State<AppState>,
    Path((channel, conversation)): Path<(String, String)>,
) -> Response {
    match state
        .pipeline
        .storage()
        .get_policy(&channel, &conversation)
        .await
    {
        Ok(policy) => Json(policy).into_response(),
        Err(e) => error_response(e),
    }
}

/// `PUT /api/v1/policies/{channel}/{conversation}` — store a full policy.
pub(crate) async fn put_policy(
    State(state): State<AppState>,
    Path((channel, conversation)): Path<(String, String)>,
    Json(policy): Json<ChannelPolicy>,
) -> Response {
    match state
        .pipeline
        .storage()
        .set_policy(&channel, &conversation, &policy)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => error_response(e),
    }
}
