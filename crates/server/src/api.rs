//! `/api/v1` — the dashboard's read-and-tune surface.
//!
//! Read endpoints report what the pipeline knows (plugins, charter, digest
//! counters, the model catalog); the writes are the per-conversation policy,
//! the team charter, and an on-demand digest send.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use ever_async_core::{ChannelPolicy, Charter};

use crate::{error_response, AppState};

/// Longest single charter rule accepted by `PUT /api/v1/charter`. A rule is a
/// sentence a nudge quotes back to an author, not a policy document.
const MAX_RULE_CHARS: usize = 500;

/// `GET /api/v1/status` — everything registered, for the plugins panel.
pub(crate) async fn status(State(state): State<AppState>) -> Response {
    Json(json!({ "plugins": state.pipeline.registry().inventory() })).into_response()
}

/// `GET /api/v1/charter` — the team's async-communication rules in force
/// (a charter saved here, else the one from config).
pub(crate) async fn charter(State(state): State<AppState>) -> Response {
    Json(json!({ "rules": state.pipeline.charter().await.rules })).into_response()
}

/// `PUT /api/v1/charter` — replace the rules every nudge cites.
///
/// An empty rules array is rejected rather than stored: the charter is the
/// justification a nudge carries, so saving none would silently turn every
/// nudge into an unexplained correction.
pub(crate) async fn put_charter(
    State(state): State<AppState>,
    Json(charter): Json<Charter>,
) -> Response {
    if charter.rules.is_empty() {
        return bad_request("charter must contain at least one rule");
    }
    if let Some(len) = charter
        .rules
        .iter()
        .map(|rule| rule.chars().count())
        .find(|len| *len > MAX_RULE_CHARS)
    {
        return bad_request(&format!(
            "charter rule is {len} characters; the limit is {MAX_RULE_CHARS}"
        ));
    }
    match state.pipeline.set_charter(&charter).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => error_response(e),
    }
}

/// `GET /api/v1/llm/models` — models the primary provider can be pointed at.
///
/// No LLM configured is a normal way to run (heuristics still fire), so that
/// answers 200 with an empty list. A provider that errors answers 502 with the
/// reason, which the dashboard shows instead of spinning on a list that will
/// never arrive.
pub(crate) async fn llm_models(State(state): State<AppState>) -> Response {
    let Some(llm) = state.pipeline.registry().llm() else {
        return Json(json!({ "models": [] })).into_response();
    };
    match llm.list_models().await {
        Ok(models) => Json(json!({ "models": models })).into_response(),
        Err(e) => upstream_failed(e),
    }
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

/// `POST /api/v1/digest/send` — deliver one digest now, with the `[digest]`
/// settings the server was started with, so a manual send is identical to a
/// scheduled one.
///
/// 202, not 200: the digest has been handed to the channel and notify
/// providers, which is as far as this process can vouch for it.
pub(crate) async fn send_digest(State(state): State<AppState>) -> Response {
    match state.pipeline.deliver_digest(&state.digest).await {
        Ok(()) => StatusCode::ACCEPTED.into_response(),
        Err(e) => upstream_failed(e),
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

/// 400 with a machine-readable reason — these are the operator's own input,
/// so unlike [`error_response`] the message is worth handing back.
fn bad_request(message: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": message }))).into_response()
}

/// 502 for a failure that came from a platform or provider we called on the
/// caller's behalf. Plugin error text names status codes and body excerpts,
/// never credentials.
fn upstream_failed(err: ever_async_core::AsyncError) -> Response {
    tracing::warn!(error = %err, "upstream call failed");
    (
        StatusCode::BAD_GATEWAY,
        Json(json!({ "error": err.to_string() })),
    )
        .into_response()
}
