//! `/api/v1` — the dashboard's read-and-tune surface.
//!
//! Read endpoints report what the pipeline knows (plugins, charter, digest
//! counters, the model catalog); the writes are the per-conversation policy,
//! the team charter, and an on-demand digest send.
//!
//! Every handler takes a [`Caller`] and states the tier it needs: reads want
//! [`Role::Viewer`], tuning policy or the charter wants [`Role::Operator`], and
//! sending a digest — the one action that reaches real people — wants
//! [`Role::Board`]. With authentication off the caller is the local board
//! principal, so every check passes and the API behaves exactly as before.
//!
//! Every scoped call also passes [`Caller::tenant`] — the tenant of the
//! *verified principal*. No route reads a tenant from its path, its query
//! string or its body, and none should ever be added: that is what stops one
//! customer from addressing another's charter and policies.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use ever_async_core::{ChannelPolicy, Charter, Role};

use crate::auth::Caller;
use crate::{error_response, AppState};

/// Longest single charter rule accepted by `PUT /api/v1/charter`. A rule is a
/// sentence a nudge quotes back to an author, not a policy document.
const MAX_RULE_CHARS: usize = 500;

/// `GET /api/v1/status` — everything registered, for the plugins panel.
pub(crate) async fn status(State(state): State<AppState>, caller: Caller) -> Response {
    if let Some(refusal) = caller.deny(Role::Viewer, "status.read") {
        return refusal;
    }
    Json(json!({ "plugins": state.pipeline.registry().inventory() })).into_response()
}

/// `GET /api/v1/charter` — the caller's own team's async-communication rules in
/// force (a charter their tenant saved, else the one from config).
pub(crate) async fn charter(State(state): State<AppState>, caller: Caller) -> Response {
    if let Some(refusal) = caller.deny(Role::Viewer, "charter.read") {
        return refusal;
    }
    let rules = state.pipeline.charter(caller.tenant()).await.rules;
    Json(json!({ "rules": rules })).into_response()
}

/// `PUT /api/v1/charter` — replace the rules every nudge cites.
///
/// An empty rules array is rejected rather than stored: the charter is the
/// justification a nudge carries, so saving none would silently turn every
/// nudge into an unexplained correction.
pub(crate) async fn put_charter(
    State(state): State<AppState>,
    caller: Caller,
    Json(charter): Json<Charter>,
) -> Response {
    if let Some(refusal) = caller.deny(Role::Operator, "charter.write") {
        return refusal;
    }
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
    match state.pipeline.set_charter(caller.tenant(), &charter).await {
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
pub(crate) async fn llm_models(State(state): State<AppState>, caller: Caller) -> Response {
    if let Some(refusal) = caller.deny(Role::Viewer, "llm.models.read") {
        return refusal;
    }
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
    caller: Caller,
    Query(q): Query<DigestQuery>,
) -> Response {
    if let Some(refusal) = caller.deny(Role::Viewer, "digest.read") {
        return refusal;
    }
    let days = q.days.unwrap_or(7).clamp(1, 90);
    match state.pipeline.digest(caller.tenant(), days).await {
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
///
/// [`Role::Board`], the only endpoint that asks for it: this is the one route
/// that pushes a message to real people, and an unwanted DM to the whole team
/// cannot be recalled.
pub(crate) async fn send_digest(State(state): State<AppState>, caller: Caller) -> Response {
    if let Some(refusal) = caller.deny(Role::Board, "digest.send") {
        return refusal;
    }
    match state
        .pipeline
        .deliver_digest(caller.tenant(), &state.digest)
        .await
    {
        Ok(()) => StatusCode::ACCEPTED.into_response(),
        Err(e) => upstream_failed(e),
    }
}

/// `GET /api/v1/policies/{channel}/{conversation}` — the stored policy, or
/// JSON `null` when none is stored (the client falls back to defaults).
/// In managed mode, `channel` is a saved chat connection ID owned by the caller.
pub(crate) async fn get_policy(
    State(state): State<AppState>,
    caller: Caller,
    Path((channel, conversation)): Path<(String, String)>,
) -> Response {
    if let Some(refusal) = caller.deny(Role::Viewer, "policy.read") {
        return refusal;
    }
    if let Some(refusal) = policy_connection_refusal(&state, caller.tenant(), &channel).await {
        return refusal;
    }
    match state
        .pipeline
        .storage()
        .get_policy(caller.tenant(), &channel, &conversation)
        .await
    {
        Ok(policy) => Json(policy).into_response(),
        Err(e) => error_response(e),
    }
}

/// `PUT /api/v1/policies/{channel}/{conversation}` — store a full policy.
///
/// The body is a **whole** [`ChannelPolicy`]; there is no partial update. The
/// rejection below exists because the derived one is discovered one field at a
/// time — `missing field 'nudge_delay_secs'`, fix it, `missing field
/// 'min_confidence'`, fix it — while `GET` on a conversation with no override
/// answers `null`, so there is nothing to copy and edit either. An operator
/// reaching for the documented "silence this channel" should be told the shape
/// once, in full.
pub(crate) async fn put_policy(
    State(state): State<AppState>,
    caller: Caller,
    Path((channel, conversation)): Path<(String, String)>,
    body: Result<Json<ChannelPolicy>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Some(refusal) = caller.deny(Role::Operator, "policy.write") {
        return refusal;
    }
    let Json(policy) = match body {
        Ok(body) => body,
        Err(rejection) => return malformed_policy(&rejection),
    };
    if let Some(refusal) = policy_connection_refusal(&state, caller.tenant(), &channel).await {
        return refusal;
    }
    match state
        .pipeline
        .storage()
        .set_policy(caller.tenant(), &channel, &conversation, &policy)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => error_response(e),
    }
}

/// Disabled connections remain configurable before activation. Credentials and
/// enabled state are checked by the runtime when a policy is actually applied.
/// Static installations retain their provider-name policy keys.
async fn policy_connection_refusal(state: &AppState, tenant: &str, id: &str) -> Option<Response> {
    state.connections.as_ref()?;
    match state.pipeline.storage().get_connection(tenant, id).await {
        Ok(Some(record))
            if record.tenant == tenant
                && record.id == id
                && matches!(record.provider.as_str(), "slack" | "discord") =>
        {
            None
        }
        Ok(_) => Some(
            (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "chat connection not found" })),
            )
                .into_response(),
        ),
        Err(error) => Some(error_response(error)),
    }
}

/// 400 for a body that is not a complete policy, carrying the whole shape the
/// endpoint wants — filled in with the defaults, so the refusal doubles as a
/// document to edit and re-send. Serialized from [`ChannelPolicy::default`]
/// rather than hand-written, so it cannot drift from the type.
fn malformed_policy(rejection: &axum::extract::rejection::JsonRejection) -> Response {
    // A named struct rather than `json!`, because `json!` funnels every value
    // through `serde_json::Value` — and that widens `min_confidence: f32` to
    // f64, printing the default 0.7 as 0.699999988079071. An example an
    // operator is told to copy has to look like something a human would type.
    #[derive(serde::Serialize)]
    struct MalformedPolicy<'a> {
        error: &'a str,
        detail: String,
        hint: &'a str,
        example: ChannelPolicy,
    }

    (
        StatusCode::BAD_REQUEST,
        Json(MalformedPolicy {
            error: "not a complete policy object",
            detail: rejection.body_text(),
            hint: "PUT replaces the whole record — there is no partial update, so every \
                   required field must be present. `example` is the default policy: edit it \
                   and send it back. GET on a conversation with no stored override answers \
                   `null`, which is why there may be nothing to copy.",
            example: ChannelPolicy::default(),
        }),
    )
        .into_response()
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
